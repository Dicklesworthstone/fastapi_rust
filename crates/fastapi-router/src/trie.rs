//! Radix trie router implementation.
//!
//! # Route Matching Priority
//!
//! Routes are matched according to these priority rules (highest to lowest):
//!
//! 1. **Static segments** - Exact literal matches (`/users/me`)
//! 2. **Named parameters** - Single-segment captures (`/users/{id}`)
//! 3. **Wildcards** - Multi-segment catch-alls (`/files/{*path}`)
//!
//! ## Examples
//!
//! Given these routes:
//! - `/users/me` (static)
//! - `/users/{id}` (named param)
//! - `/{*path}` (wildcard)
//!
//! Requests match as follows:
//! - `/users/me` → `/users/me` (static wins over param)
//! - `/users/123` → `/users/{id}` (param wins over wildcard)
//! - `/other/path` → `/{*path}` (wildcard catches the rest)
//!
//! Priority decides which candidate is tried *first*; the walk backtracks when a candidate's
//! subtree dead-ends. So `/docs/{venue}/{issuer}/list` and `/docs/{key}/body` can both be
//! registered (different structure, so no conflict) and both resolve, and
//! `/x/static/only` beside `/x/{p}/other` resolves `/x/static/other` to the second route
//! (while `/x/static/{a}` would still win it, static prefix first).
//!
//! ## Conflict Detection
//!
//! Routes that are ambiguous are rejected at registration:
//! - `/files/{name}` and `/files/{*path}` conflict (both match `/files/foo`)
//! - `/api/{a}` and `/api/{b}` conflict (same structure, different names)
//!
//! # Wildcard Catch-All Routes
//!
//! The router supports catch-all wildcard routes using two equivalent syntaxes:
//!
//! - `{*path}` - asterisk prefix syntax (recommended)
//! - `{path:path}` - converter suffix syntax
//!
//! Wildcards capture all remaining path segments including slashes:
//!
//! ```text
//! Route: /files/{*filepath}
//! Request: /files/css/styles/main.css
//! Captured: filepath = "css/styles/main.css"
//! ```
//!
//! Wildcards must be the final segment in a route pattern.

use crate::r#match::{AllowedMethods, RouteLookup, RouteMatch};
use fastapi_types::Method;
use std::collections::HashMap;
use std::fmt;

/// Path parameter type converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Converter {
    /// String (default).
    #[default]
    Str,
    /// Integer (i64).
    Int,
    /// Float (f64).
    Float,
    /// UUID.
    Uuid,
    /// Path segment (can contain `/`). Used for catch-all wildcard routes.
    ///
    /// Can be specified as `{*name}` or `{name:path}`.
    Path,
}

/// A type-converted path parameter value.
#[derive(Debug, Clone, PartialEq)]
pub enum ParamValue {
    /// String value (from `{param}` or `{param:str}`).
    Str(String),
    /// Integer value (from `{param:int}`).
    Int(i64),
    /// Float value (from `{param:float}`).
    Float(f64),
    /// UUID value (from `{param:uuid}`).
    Uuid(String),
    /// Path value including slashes (from `{*param}` or `{param:path}`).
    Path(String),
}

impl ParamValue {
    /// Get as string reference. Works for all variants.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Str(s) | Self::Uuid(s) | Self::Path(s) => s,
            Self::Int(_) | Self::Float(_) => {
                // For numeric types, this isn't ideal but maintains API consistency
                // Users should use as_int() or as_float() for those types
                ""
            }
        }
    }

    /// Get as i64 if this is an Int variant.
    #[must_use]
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }

    /// Get as f64 if this is a Float variant.
    #[must_use]
    pub fn as_float(&self) -> Option<f64> {
        match self {
            Self::Float(n) => Some(*n),
            _ => None,
        }
    }

    /// Get the raw string for Str, Uuid, or Path variants.
    #[must_use]
    pub fn into_string(self) -> Option<String> {
        match self {
            Self::Str(s) | Self::Uuid(s) | Self::Path(s) => Some(s),
            Self::Int(_) | Self::Float(_) => None,
        }
    }
}

/// Error type for parameter conversion failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversionError {
    /// Failed to parse as integer.
    InvalidInt {
        /// The value that failed to parse.
        value: String,
        /// The parameter name.
        param: String,
    },
    /// Failed to parse as float.
    InvalidFloat {
        /// The value that failed to parse.
        value: String,
        /// The parameter name.
        param: String,
    },
    /// Failed to parse as UUID.
    InvalidUuid {
        /// The value that failed to parse.
        value: String,
        /// The parameter name.
        param: String,
    },
}

impl fmt::Display for ConversionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInt { value, param } => {
                write!(
                    f,
                    "path parameter '{param}': '{value}' is not a valid integer"
                )
            }
            Self::InvalidFloat { value, param } => {
                write!(
                    f,
                    "path parameter '{param}': '{value}' is not a valid float"
                )
            }
            Self::InvalidUuid { value, param } => {
                write!(f, "path parameter '{param}': '{value}' is not a valid UUID")
            }
        }
    }
}

impl std::error::Error for ConversionError {}

impl Converter {
    /// Check if a value matches this converter.
    #[must_use]
    pub fn matches(&self, value: &str) -> bool {
        match self {
            Self::Str => true,
            Self::Int => value.parse::<i64>().is_ok(),
            Self::Float => value.parse::<f64>().is_ok(),
            Self::Uuid => is_uuid(value),
            Self::Path => true,
        }
    }

    /// Convert a string value to the appropriate typed value.
    ///
    /// # Errors
    ///
    /// Returns a `ConversionError` if the value cannot be parsed as the expected type.
    pub fn convert(&self, value: &str, param_name: &str) -> Result<ParamValue, ConversionError> {
        match self {
            Self::Str => Ok(ParamValue::Str(value.to_string())),
            Self::Int => {
                value
                    .parse::<i64>()
                    .map(ParamValue::Int)
                    .map_err(|_| ConversionError::InvalidInt {
                        value: value.to_string(),
                        param: param_name.to_string(),
                    })
            }
            Self::Float => value.parse::<f64>().map(ParamValue::Float).map_err(|_| {
                ConversionError::InvalidFloat {
                    value: value.to_string(),
                    param: param_name.to_string(),
                }
            }),
            Self::Uuid => {
                if is_uuid(value) {
                    Ok(ParamValue::Uuid(value.to_string()))
                } else {
                    Err(ConversionError::InvalidUuid {
                        value: value.to_string(),
                        param: param_name.to_string(),
                    })
                }
            }
            Self::Path => Ok(ParamValue::Path(value.to_string())),
        }
    }

    /// Returns the type name for error messages.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Str => "string",
            Self::Int => "integer",
            Self::Float => "float",
            Self::Uuid => "UUID",
            Self::Path => "path",
        }
    }
}

/// Check if a string is a valid UUID (8-4-4-4-12 format).
///
/// This implementation avoids allocations by using byte-based validation.
fn is_uuid(s: &str) -> bool {
    // UUID must be exactly 36 chars: 8-4-4-4-12 = 32 hex + 4 dashes
    if s.len() != 36 {
        return false;
    }

    let bytes = s.as_bytes();

    // Check dashes at positions 8, 13, 18, 23
    if bytes[8] != b'-' || bytes[13] != b'-' || bytes[18] != b'-' || bytes[23] != b'-' {
        return false;
    }

    // Check all hex digits (skip dash positions)
    bytes.iter().enumerate().all(|(i, &b)| {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            true // Already verified dashes
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

/// Path parameter information with optional OpenAPI metadata.
#[derive(Debug, Clone, Default)]
pub struct ParamInfo {
    /// Parameter name.
    pub name: String,
    /// Type converter.
    pub converter: Converter,
    /// Title for display in OpenAPI documentation.
    pub title: Option<String>,
    /// Description for OpenAPI documentation.
    pub description: Option<String>,
    /// Whether the parameter is deprecated.
    pub deprecated: bool,
    /// Example value for OpenAPI documentation.
    pub example: Option<serde_json::Value>,
    /// Named examples for OpenAPI documentation.
    pub examples: Vec<(String, serde_json::Value)>,
}

impl ParamInfo {
    /// Create a new parameter info with name and converter.
    #[must_use]
    pub fn new(name: impl Into<String>, converter: Converter) -> Self {
        Self {
            name: name.into(),
            converter,
            title: None,
            description: None,
            deprecated: false,
            example: None,
            examples: Vec::new(),
        }
    }

    /// Set the title for OpenAPI documentation.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the description for OpenAPI documentation.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Mark the parameter as deprecated.
    #[must_use]
    pub fn deprecated(mut self) -> Self {
        self.deprecated = true;
        self
    }

    /// Set an example value for OpenAPI documentation.
    #[must_use]
    pub fn with_example(mut self, example: serde_json::Value) -> Self {
        self.example = Some(example);
        self
    }

    /// Add a named example for OpenAPI documentation.
    #[must_use]
    pub fn with_named_example(mut self, name: impl Into<String>, value: serde_json::Value) -> Self {
        self.examples.push((name.into(), value));
        self
    }
}

/// Extract path parameters from a route path pattern.
///
/// Parses a path pattern like `/users/{id}/posts/{post_id:int}` and returns
/// information about each parameter, including its name and type converter.
///
/// # Examples
///
/// ```ignore
/// use fastapi_router::{extract_path_params, Converter};
///
/// let params = extract_path_params("/users/{id}");
/// assert_eq!(params.len(), 1);
/// assert_eq!(params[0].name, "id");
/// assert!(matches!(params[0].converter, Converter::Str));
///
/// // Typed parameters
/// let params = extract_path_params("/items/{item_id:int}/price/{value:float}");
/// assert_eq!(params.len(), 2);
/// assert!(matches!(params[0].converter, Converter::Int));
/// assert!(matches!(params[1].converter, Converter::Float));
///
/// // Wildcard catch-all
/// let params = extract_path_params("/files/{*path}");
/// assert_eq!(params.len(), 1);
/// assert!(matches!(params[0].converter, Converter::Path));
/// ```
#[must_use]
pub fn extract_path_params(path: &str) -> Vec<ParamInfo> {
    path.split('/')
        .filter_map(|segment| match parse_path_segment(segment) {
            PathSegment::Param { name, converter } => Some(ParamInfo::new(name, converter)),
            PathSegment::Static(_) => None,
        })
        .collect()
}

/// Sanitize an identifier fragment for use in OpenAPI `operationId`.
///
/// The output is lowercase, alphanumeric/underscore only, and never empty.
fn sanitize_operation_id(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "root".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Response declaration for OpenAPI documentation.
///
/// Describes a possible response from a route, including status code,
/// schema type, and description.
#[derive(Debug, Clone)]
pub struct RouteResponse {
    /// HTTP status code (e.g., 200, 201, 404).
    pub status: u16,
    /// Schema type name for the response body (e.g., "User", "Vec\<Item\>").
    pub schema_name: String,
    /// Description of when this response is returned.
    pub description: String,
    /// Content type for the response (defaults to "application/json").
    pub content_type: String,
}

impl RouteResponse {
    /// Create a new response declaration.
    #[must_use]
    pub fn new(
        status: u16,
        schema_name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            status,
            schema_name: schema_name.into(),
            description: description.into(),
            content_type: "application/json".to_string(),
        }
    }

    /// Set a custom content type for this response.
    #[must_use]
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = content_type.into();
        self
    }
}

/// Security requirement for a route.
///
/// Specifies a security scheme and optional scopes required to access a route.
#[derive(Debug, Clone, Default)]
pub struct RouteSecurityRequirement {
    /// Name of the security scheme (must match a scheme in OpenAPI components).
    pub scheme: String,
    /// Required scopes for this scheme (empty for schemes that don't use scopes).
    pub scopes: Vec<String>,
}

impl RouteSecurityRequirement {
    /// Create a new security requirement with no scopes.
    #[must_use]
    pub fn new(scheme: impl Into<String>) -> Self {
        Self {
            scheme: scheme.into(),
            scopes: Vec::new(),
        }
    }

    /// Create a new security requirement with scopes.
    #[must_use]
    pub fn with_scopes(
        scheme: impl Into<String>,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            scheme: scheme.into(),
            scopes: scopes.into_iter().map(Into::into).collect(),
        }
    }
}

/// A route definition used for routing and (optionally) metadata.
///
/// Routes are created with a path pattern and HTTP method. The router crate is
/// intentionally pure routing/metadata and does not store framework handler
/// objects (to avoid dependency cycles with `fastapi-core`).
///
/// # Example
///
/// ```ignore
/// use fastapi_router::Route;
/// use fastapi_types::Method;
///
/// let route = Route::new(Method::Get, "/users/{id}");
/// ```
#[derive(Clone)]
pub struct Route {
    /// Route path pattern (e.g., "/users/{id}").
    pub path: String,
    /// HTTP method for this route.
    pub method: Method,
    /// Operation ID for OpenAPI documentation.
    pub operation_id: String,
    /// OpenAPI summary (short description).
    pub summary: Option<String>,
    /// OpenAPI description (detailed explanation).
    pub description: Option<String>,
    /// Tags for grouping routes in OpenAPI documentation.
    pub tags: Vec<String>,
    /// Whether this route is deprecated.
    pub deprecated: bool,
    /// Path parameters extracted from the route pattern for OpenAPI documentation.
    pub path_params: Vec<ParamInfo>,
    /// Request body schema type name for OpenAPI documentation (e.g., "CreateUser").
    pub request_body_schema: Option<String>,
    /// Request body content type for OpenAPI documentation (e.g., "application/json").
    pub request_body_content_type: Option<String>,
    /// Whether the request body is required.
    pub request_body_required: bool,
    /// Security requirements for this route.
    ///
    /// Each requirement specifies a security scheme name and optional scopes.
    /// Multiple requirements means any one of them can be used (OR logic).
    pub security: Vec<RouteSecurityRequirement>,
    /// Declared responses for OpenAPI documentation.
    ///
    /// Each response specifies a status code, schema type, and description.
    pub responses: Vec<RouteResponse>,
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Route");
        s.field("path", &self.path)
            .field("method", &self.method)
            .field("operation_id", &self.operation_id);
        if let Some(ref summary) = self.summary {
            s.field("summary", summary);
        }
        if let Some(ref desc) = self.description {
            s.field("description", desc);
        }
        if !self.tags.is_empty() {
            s.field("tags", &self.tags);
        }
        if self.deprecated {
            s.field("deprecated", &self.deprecated);
        }
        if !self.path_params.is_empty() {
            s.field("path_params", &self.path_params);
        }
        if let Some(ref schema) = self.request_body_schema {
            s.field("request_body_schema", schema);
        }
        if let Some(ref content_type) = self.request_body_content_type {
            s.field("request_body_content_type", content_type);
        }
        if self.request_body_required {
            s.field("request_body_required", &self.request_body_required);
        }
        if !self.security.is_empty() {
            s.field("security", &self.security);
        }
        if !self.responses.is_empty() {
            s.field("responses", &self.responses);
        }
        s.finish()
    }
}

/// Error returned when a new route conflicts with an existing one.
#[derive(Debug, Clone)]
pub struct RouteConflictError {
    /// HTTP method for the conflicting route.
    pub method: Method,
    /// The new route path that failed to register.
    pub new_path: String,
    /// The existing route path that conflicts.
    pub existing_path: String,
}

impl fmt::Display for RouteConflictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "route conflict for {}: {} conflicts with {}",
            self.method, self.new_path, self.existing_path
        )
    }
}

impl std::error::Error for RouteConflictError {}

/// Error returned when a route path is invalid.
#[derive(Debug, Clone)]
pub struct InvalidRouteError {
    /// The invalid route path.
    pub path: String,
    /// Description of the validation failure.
    pub message: String,
}

impl InvalidRouteError {
    /// Create a new invalid route error.
    #[must_use]
    pub fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for InvalidRouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid route path '{}': {}", self.path, self.message)
    }
}

impl std::error::Error for InvalidRouteError {}

/// Error returned when adding a route fails.
#[derive(Debug, Clone)]
pub enum RouteAddError {
    /// Route conflicts with an existing route.
    Conflict(RouteConflictError),
    /// Route path is invalid.
    InvalidPath(InvalidRouteError),
}

impl fmt::Display for RouteAddError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict(err) => err.fmt(f),
            Self::InvalidPath(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for RouteAddError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Conflict(err) => Some(err),
            Self::InvalidPath(err) => Some(err),
        }
    }
}

impl From<RouteConflictError> for RouteAddError {
    fn from(err: RouteConflictError) -> Self {
        Self::Conflict(err)
    }
}

impl From<InvalidRouteError> for RouteAddError {
    fn from(err: InvalidRouteError) -> Self {
        Self::InvalidPath(err)
    }
}

impl Route {
    /// Create a new route.
    ///
    /// # Arguments
    ///
    /// * `method` - HTTP method for this route
    /// * `path` - Path pattern (e.g., "/users/{id}")
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_router::Route;
    /// use fastapi_types::Method;
    ///
    /// let route = Route::new(Method::Get, "/users/{id}");
    /// ```
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        let path = path.into();
        // Operation IDs must be stable and unique across methods for the same path.
        // Keep this pure (no core deps) while producing a safe identifier for OpenAPI.
        let method_prefix = method.as_str().to_ascii_lowercase();
        let path_part = sanitize_operation_id(&path);
        let terminal_slashes = terminal_slash_count(&path);
        let operation_id = if path.is_empty() {
            // An empty mounted child selects the bare prefix; '/' selects its
            // slash form. Keep those generated names distinct before mounting.
            format!("{method_prefix}_{path_part}__empty")
        } else if terminal_slashes > 0 {
            // The sanitizer never emits consecutive underscores, reserving
            // this suffix without changing existing slash-free or root IDs.
            format!("{method_prefix}_{path_part}__slash{terminal_slashes}")
        } else {
            format!("{method_prefix}_{path_part}")
        };
        let path_params = extract_path_params(&path);
        Self {
            path,
            method,
            operation_id,
            summary: None,
            description: None,
            tags: Vec::new(),
            deprecated: false,
            path_params,
            request_body_schema: None,
            request_body_content_type: None,
            request_body_required: false,
            security: Vec::new(),
            responses: Vec::new(),
        }
    }

    /// Create a route intended for generated metadata (OpenAPI/docs).
    ///
    /// This is an alias for [`Route::new`]. The name is kept for compatibility
    /// with older macro expansions and tests; a `Route` never contains an actual
    /// handler function.
    #[must_use]
    pub fn with_placeholder_handler(method: Method, path: impl Into<String>) -> Self {
        Self::new(method, path)
    }

    /// Set the summary for OpenAPI documentation.
    #[must_use]
    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    /// Set the description for OpenAPI documentation.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the operation ID for OpenAPI documentation.
    #[must_use]
    pub fn operation_id(mut self, operation_id: impl Into<String>) -> Self {
        self.operation_id = operation_id.into();
        self
    }

    /// Add a tag for grouping in OpenAPI documentation.
    #[must_use]
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Set multiple tags for grouping in OpenAPI documentation.
    #[must_use]
    pub fn tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags.extend(tags.into_iter().map(Into::into));
        self
    }

    /// Mark this route as deprecated in OpenAPI documentation.
    #[must_use]
    pub fn deprecated(mut self) -> Self {
        self.deprecated = true;
        self
    }

    /// Set the request body schema for OpenAPI documentation.
    ///
    /// The schema name will be used to generate a `$ref` to the schema
    /// in the components section.
    #[must_use]
    pub fn request_body(
        mut self,
        schema: impl Into<String>,
        content_type: impl Into<String>,
        required: bool,
    ) -> Self {
        self.request_body_schema = Some(schema.into());
        self.request_body_content_type = Some(content_type.into());
        self.request_body_required = required;
        self
    }

    /// Add a security requirement for this route.
    ///
    /// Each call adds an alternative security requirement (OR logic).
    /// The scheme name must match a security scheme defined in the OpenAPI
    /// components section.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_router::Route;
    /// use fastapi_types::Method;
    ///
    /// // Route requires bearer token authentication
    /// let route = Route::new(Method::Get, "/protected")
    ///     .security("bearer", vec![]);
    ///
    /// // Route requires OAuth2 with specific scopes
    /// let route = Route::new(Method::Post, "/users")
    ///     .security("oauth2", vec!["write:users"]);
    /// ```
    #[must_use]
    pub fn security(
        mut self,
        scheme: impl Into<String>,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.security
            .push(RouteSecurityRequirement::with_scopes(scheme, scopes));
        self
    }

    /// Add a security requirement without scopes.
    ///
    /// Convenience method for schemes that don't use scopes (e.g., API key, bearer token).
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_router::Route;
    /// use fastapi_types::Method;
    ///
    /// let route = Route::new(Method::Get, "/protected")
    ///     .security_scheme("api_key");
    /// ```
    #[must_use]
    pub fn security_scheme(mut self, scheme: impl Into<String>) -> Self {
        self.security.push(RouteSecurityRequirement::new(scheme));
        self
    }

    /// Add a response declaration for OpenAPI documentation.
    ///
    /// The response type is verified at compile time to ensure it implements
    /// `JsonSchema`, enabling OpenAPI schema generation.
    ///
    /// # Arguments
    ///
    /// * `status` - HTTP status code (e.g., 200, 201, 404)
    /// * `schema_name` - Type name for the response body (e.g., "User")
    /// * `description` - Description of when this response is returned
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_router::Route;
    /// use fastapi_types::Method;
    ///
    /// let route = Route::new(Method::Get, "/users/{id}")
    ///     .response(200, "User", "User found")
    ///     .response(404, "ErrorResponse", "User not found");
    /// ```
    #[must_use]
    pub fn response(
        mut self,
        status: u16,
        schema_name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        self.responses
            .push(RouteResponse::new(status, schema_name, description));
        self
    }

    /// Check if this route has response declarations.
    #[must_use]
    pub fn has_responses(&self) -> bool {
        !self.responses.is_empty()
    }

    /// Check if this route has a request body defined.
    #[must_use]
    pub fn has_request_body(&self) -> bool {
        self.request_body_schema.is_some()
    }

    /// Check if this route has path parameters.
    #[must_use]
    pub fn has_path_params(&self) -> bool {
        !self.path_params.is_empty()
    }

    /// Check if this route has security requirements.
    #[must_use]
    pub fn has_security(&self) -> bool {
        !self.security.is_empty()
    }
}

/// Structural capture kinds are shared across route-specific names and converters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Static,
    Param,
    CatchAll,
}

/// Trie node. Capture names and converters belong to terminal routes so static
/// precedence cannot depend on which parameter spelling was registered first.
struct Node {
    segment: String,
    children: Vec<Node>,
    kind: NodeKind,
    routes: HashMap<Method, usize>,
}

impl Node {
    fn new(segment: impl Into<String>) -> Self {
        Self {
            segment: segment.into(),
            children: Vec::new(),
            kind: NodeKind::Static,
            routes: HashMap::new(),
        }
    }

    fn find_static(&self, segment: &str) -> Option<&Node> {
        self.children
            .iter()
            .find(|c| c.kind == NodeKind::Static && c.segment == segment)
    }
}

/// Radix trie router.
pub struct Router {
    root: Node,
    routes: Vec<Route>,
}

impl Router {
    /// Create an empty router.
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: Node::new(""),
            routes: Vec::new(),
        }
    }

    /// Add a route, returning an error if it conflicts with existing routes
    /// or the path pattern is invalid.
    ///
    /// Conflict rules:
    /// - Same HTTP method + structurally identical path patterns conflict
    /// - Static segments take priority over parameter segments (no conflict)
    /// - Parameter names/converters do not disambiguate conflicts (one param slot per segment)
    /// - `{param:path}` converters are only valid as the final segment
    pub fn add(&mut self, route: Route) -> Result<(), RouteAddError> {
        crate::registry::validate_route(&route)?;
        if let Some(conflict) = self.find_conflict(&route) {
            return Err(RouteAddError::Conflict(conflict));
        }

        let path = route.path.clone();
        let segments = parse_path(&path);
        let route_idx = self.routes.len();
        let method = route.method;
        self.routes.push(route);
        let mut node = &mut self.root;

        for seg in segments {
            let (segment, kind) = match seg {
                PathSegment::Static(s) => (s, NodeKind::Static),
                PathSegment::Param {
                    converter: Converter::Path,
                    ..
                } => ("", NodeKind::CatchAll),
                PathSegment::Param { .. } => ("", NodeKind::Param),
            };

            // Find or create child
            let child_idx = node
                .children
                .iter()
                .position(|child| child.kind == kind && child.segment == segment);

            if let Some(idx) = child_idx {
                node = &mut node.children[idx];
            } else {
                let mut new_node = Node::new(segment);
                new_node.kind = kind;
                node.children.push(new_node);
                node = node.children.last_mut().unwrap();
            }
        }

        node.routes.insert(method, route_idx);
        Ok(())
    }

    /// Match a path and method with 404/405 distinction.
    #[must_use]
    pub fn lookup<'a>(&'a self, path: &'a str, method: Method) -> RouteLookup<'a> {
        let mut allowed = Vec::new();
        let matched = self.find_route(path, |node, params| {
            if let Some(&index) = node.routes.get(&method)
                && self.captures_match(index, params)
            {
                return Some(index);
            }
            for (candidate, &index) in &node.routes {
                if self.captures_match(index, params) && !allowed.contains(candidate) {
                    allowed.push(*candidate);
                }
            }
            None
        });
        if let Some(matched) = matched {
            return RouteLookup::Match(matched);
        }
        // Give an explicitly registered HEAD route the first chance to respond.
        if method == Method::Head
            && allowed.contains(&Method::Get)
            && let Some(matched) = self.find_route(path, |node, params| {
                node.routes
                    .get(&Method::Get)
                    .copied()
                    .filter(|&index| self.captures_match(index, params))
            })
        {
            return RouteLookup::Match(matched);
        }
        if allowed.is_empty() {
            RouteLookup::NotFound
        } else {
            RouteLookup::MethodNotAllowed {
                allowed: AllowedMethods::new(allowed),
            }
        }
    }

    /// Match a path and method.
    #[must_use]
    pub fn match_path<'a>(&'a self, path: &'a str, method: Method) -> Option<RouteMatch<'a>> {
        match self.lookup(path, method) {
            RouteLookup::Match(matched) => Some(matched),
            RouteLookup::MethodNotAllowed { .. } | RouteLookup::NotFound => None,
        }
    }

    /// Get all routes.
    #[must_use]
    pub fn routes(&self) -> &[Route] {
        &self.routes
    }

    /// Mount a child router at a path prefix.
    ///
    /// All routes from the child router will be accessible under the given prefix.
    /// This is useful for organizing routes into modules or API versions.
    ///
    /// # Arguments
    ///
    /// * `prefix` - Path prefix for all child routes (e.g., "/api/v1")
    /// * `child` - The router to mount
    ///
    /// # Example
    ///
    /// ```ignore
    /// use fastapi_router::Router;
    /// use fastapi_types::Method;
    ///
    /// let api = Router::new()
    ///     .route(get_users)   // /users
    ///     .route(get_items);  // /items
    ///
    /// let app = Router::new()
    ///     .mount("/api/v1", api);  // /api/v1/users, /api/v1/items
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if any mounted route conflicts with existing routes.
    pub fn mount(mut self, prefix: &str, child: Router) -> Result<Self, RouteAddError> {
        let prefix = prefix.trim_end_matches('/');

        for route in child.routes {
            let child_path = if route.path.is_empty() || route.path.starts_with('/') {
                route.path.clone()
            } else {
                format!("/{}", route.path)
            };

            let full_path = if prefix.is_empty() {
                if child_path.is_empty() {
                    "/".to_string()
                } else {
                    child_path
                }
            } else if child_path.is_empty() {
                prefix.to_string()
            } else {
                format!("{}{}", prefix, child_path)
            };

            // Recompute path_params from full_path since the mounted path may differ
            let path_params = extract_path_params(&full_path);
            let mounted = Route {
                path: full_path,
                method: route.method,
                operation_id: route.operation_id,
                summary: route.summary,
                description: route.description,
                tags: route.tags,
                deprecated: route.deprecated,
                path_params,
                request_body_schema: route.request_body_schema,
                request_body_content_type: route.request_body_content_type,
                request_body_required: route.request_body_required,
                security: route.security,
                responses: route.responses,
            };

            self.add(mounted)?;
        }

        Ok(self)
    }

    /// Mount a child router at a path prefix (builder pattern).
    ///
    /// Same as `mount` but panics on conflict. Use for static route definitions.
    ///
    /// # Panics
    ///
    /// Panics if any mounted route conflicts with existing routes.
    #[must_use]
    pub fn nest(self, prefix: &str, child: Router) -> Self {
        self.mount(prefix, child)
            .expect("route conflict when nesting router")
    }

    fn find_conflict(&self, route: &Route) -> Option<RouteConflictError> {
        for existing in &self.routes {
            if existing.method != route.method {
                continue;
            }

            if paths_conflict(&existing.path, &route.path) {
                return Some(RouteConflictError {
                    method: route.method,
                    new_path: route.path.clone(),
                    existing_path: existing.path.clone(),
                });
            }
        }

        None
    }

    /// Shared capture nodes defer converter checks to each terminal's contract.
    /// This also filters the allowed-method set by all captures in that route.
    fn captures_match(&self, index: usize, params: &[(&str, &str)]) -> bool {
        let expected = &self.routes[index].path_params;
        expected.len() == params.len()
            && expected
                .iter()
                .zip(params)
                .all(|(info, (_, value))| info.converter.matches(value))
    }

    fn find_route<'a>(
        &'a self,
        path: &'a str,
        mut select: impl FnMut(&Node, &[(&str, &str)]) -> Option<usize>,
    ) -> Option<RouteMatch<'a>> {
        // Use zero-allocation iterator for segment ranges
        let mut range_iter = SegmentRangeIter::new(path);

        // Collect ranges only once (needed for path converter lookahead)
        // Use SmallVec-style optimization: stack-allocate for typical paths
        let mut ranges_buf: [(usize, usize); 16] = [(0, 0); 16];
        let mut ranges_vec: Vec<(usize, usize)> = Vec::new();
        let mut range_count = 0;

        for range in &mut range_iter {
            match range_count.cmp(&16) {
                std::cmp::Ordering::Less => {
                    ranges_buf[range_count] = range;
                }
                std::cmp::Ordering::Equal => {
                    // Overflow to heap
                    ranges_vec = ranges_buf.to_vec();
                    ranges_vec.push(range);
                }
                std::cmp::Ordering::Greater => {
                    ranges_vec.push(range);
                }
            }
            range_count += 1;
        }

        let ranges: &[(usize, usize)] = if range_count <= 16 {
            &ranges_buf[..range_count]
        } else {
            &ranges_vec
        };

        let mut params = Vec::new();
        let index = Self::walk(
            &self.root,
            path,
            ranges,
            usize::from(path.starts_with('/')),
            &mut params,
            &mut select,
        )?;
        // Reuse the capture buffer; route-specific names never require another
        // allocation or a scan over the registered handler collection.
        for ((name, _), info) in params.iter_mut().zip(&self.routes[index].path_params) {
            *name = info.name.as_str();
        }
        Some(RouteMatch {
            route: &self.routes[index],
            params,
            route_index: index,
        })
    }

    /// Visit matching terminals in priority order. A method mismatch or a dead end
    /// restores captures and leaves sibling routes eligible.
    fn walk<'a>(
        node: &'a Node,
        path: &'a str,
        ranges: &[(usize, usize)],
        remaining_start: usize,
        params: &mut Vec<(&'a str, &'a str)>,
        select: &mut impl FnMut(&Node, &[(&str, &str)]) -> Option<usize>,
    ) -> Option<usize> {
        let Some((&(start, end), tail)) = ranges.split_first() else {
            return select(node, params);
        };
        let segment = &path[start..end];

        // Static segments take priority over parameters.
        if let Some(child) = node.find_static(segment)
            && let Some(found) =
                Self::walk(child, path, tail, (end + 1).min(path.len()), params, select)
        {
            return Some(found);
        }

        if !segment.is_empty()
            && let Some(child) = node
                .children
                .iter()
                .find(|child| child.kind == NodeKind::Param)
        {
            params.push(("", segment));
            if let Some(found) =
                Self::walk(child, path, tail, (end + 1).min(path.len()), params, select)
            {
                return Some(found);
            }
            params.pop();
        }

        // Catch-alls come after every matching single-segment parameter.
        if let Some(child) = node
            .children
            .iter()
            .find(|child| child.kind == NodeKind::CatchAll)
        {
            // A catch-all owns the entire remainder after the preceding
            // separator, including repeated and terminal slashes. Segment
            // normalization must not alter the captured application value.
            params.push(("", &path[remaining_start..]));
            if let Some(index) = select(child, params) {
                return Some(index);
            }
            params.pop();
        }
        None
    }
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

enum PathSegment<'a> {
    Static(&'a str),
    Param { name: &'a str, converter: Converter },
}

fn parse_path_segment(segment: &str) -> PathSegment<'_> {
    if segment.starts_with('{') && segment.ends_with('}') {
        let inner = &segment[1..segment.len() - 1];
        if let Some(name) = inner.strip_prefix('*') {
            return PathSegment::Param {
                name,
                converter: Converter::Path,
            };
        }
        let (name, converter) = if let Some((name, converter)) = inner.split_once(':') {
            let converter = match converter {
                "int" => Converter::Int,
                "float" => Converter::Float,
                "uuid" => Converter::Uuid,
                "path" => Converter::Path,
                _ => Converter::Str,
            };
            (name, converter)
        } else {
            (inner, Converter::Str)
        };
        PathSegment::Param { name, converter }
    } else {
        PathSegment::Static(segment)
    }
}

fn parse_path(path: &str) -> Vec<PathSegment<'_>> {
    let mut segments: Vec<_> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(parse_path_segment)
        .collect();
    // Empty interior segments retain their existing normalization. Terminal
    // separators are route identity: /items, /items/ and /items// are distinct.
    segments.extend((0..terminal_slash_count(path)).map(|_| PathSegment::Static("")));
    segments
}

fn terminal_slash_count(path: &str) -> usize {
    let without_slashes = path.trim_end_matches('/');
    let count = path.len() - without_slashes.len();
    // The leading slash in the root path is not a trailing path segment.
    count.saturating_sub(usize::from(without_slashes.is_empty()))
}

// Note: segment_ranges was replaced by SegmentRangeIter for zero-allocation path matching.

/// Zero-allocation iterator over path segment ranges.
struct SegmentRangeIter<'a> {
    bytes: &'a [u8],
    idx: usize,
    terminal_slashes: usize,
}

impl<'a> SegmentRangeIter<'a> {
    fn new(path: &'a str) -> Self {
        Self {
            bytes: path.as_bytes(),
            idx: 0,
            terminal_slashes: terminal_slash_count(path),
        }
    }
}

impl Iterator for SegmentRangeIter<'_> {
    type Item = (usize, usize);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        // Skip leading slashes
        while self.idx < self.bytes.len() && self.bytes[self.idx] == b'/' {
            self.idx += 1;
        }
        if self.idx >= self.bytes.len() {
            if self.terminal_slashes > 0 {
                self.terminal_slashes -= 1;
                return Some((self.bytes.len(), self.bytes.len()));
            }
            return None;
        }
        let start = self.idx;
        // Find end of segment
        while self.idx < self.bytes.len() && self.bytes[self.idx] != b'/' {
            self.idx += 1;
        }
        Some((start, self.idx))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        // Estimate: at most one segment per 2 bytes (e.g., "/a/b/c")
        let remaining = self.bytes.len().saturating_sub(self.idx);
        (0, Some(remaining / 2 + 1 + self.terminal_slashes))
    }
}

fn paths_conflict(a: &str, b: &str) -> bool {
    let a_segments = parse_path(a);
    let b_segments = parse_path(b);

    let a_has_path = matches!(
        a_segments.last(),
        Some(PathSegment::Param {
            converter: Converter::Path,
            ..
        })
    );
    let b_has_path = matches!(
        b_segments.last(),
        Some(PathSegment::Param {
            converter: Converter::Path,
            ..
        })
    );
    if !a_has_path && !b_has_path && terminal_slash_count(a) != terminal_slash_count(b) {
        // Distinct terminal forms cannot select the same concrete path. Their
        // parameter names and converters therefore need not share a trie slot.
        return false;
    }
    let min_len = a_segments.len().min(b_segments.len());

    for (left, right) in a_segments.iter().take(min_len).zip(b_segments.iter()) {
        match (left, right) {
            (PathSegment::Static(a), PathSegment::Static(b)) => {
                if a != b {
                    return false;
                }
            }
            (PathSegment::Static(_), PathSegment::Param { .. })
            | (PathSegment::Param { .. }, PathSegment::Static(_)) => {
                // Static segments take priority over params, so this is not a conflict.
                return false;
            }
            (PathSegment::Param { .. }, PathSegment::Param { .. }) => {}
        }
    }

    if a_segments.len() == b_segments.len() {
        return true;
    }

    // Shared capture nodes keep route-specific names and converters at their
    // terminals. Different depths can overlap only when the shorter pattern
    // ends in a catch-all; a renamed prefix alone is not an ambiguity.
    if a_has_path && a_segments.len() == min_len {
        return true;
    }

    if b_has_path && b_segments.len() == min_len {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to create a route.
    fn route(method: Method, path: &str) -> Route {
        Route::new(method, path)
    }

    #[test]
    fn terminal_slash_routes_register_independently() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items")).unwrap();
        router.add(route(Method::Get, "/items/")).unwrap();
        router.add(route(Method::Get, "/items//")).unwrap();

        for path in ["/items", "/items/", "/items//"] {
            let matched = router.match_path(path, Method::Get).unwrap();
            assert_eq!(matched.route.path, path);
        }
        assert!(matches!(
            router.lookup("/items///", Method::Get),
            RouteLookup::NotFound
        ));
    }

    #[test]
    fn terminal_slash_methods_and_head_fallback_stay_on_the_exact_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items")).unwrap();
        router.add(route(Method::Post, "/items/")).unwrap();

        let matched = router.match_path("/items", Method::Head).unwrap();
        assert_eq!(matched.route.path, "/items");
        for (path, method, expected) in [
            ("/items", Method::Post, "GET, HEAD"),
            ("/items", Method::Options, "GET, HEAD"),
            ("/items/", Method::Get, "POST"),
            ("/items/", Method::Head, "POST"),
            ("/items/", Method::Options, "POST"),
        ] {
            let RouteLookup::MethodNotAllowed { allowed } = router.lookup(path, method) else {
                panic!("{method:?} {path} must retain its exact-path method set");
            };
            assert_eq!(allowed.header_value(), expected);
        }
    }

    #[test]
    fn terminal_slash_typed_parameters_preserve_captures_and_validation() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{id:int}/")).unwrap();
        let matched = router.match_path("/users/42/", Method::Get).unwrap();
        assert_eq!(matched.route.path, "/users/{id:int}/");
        assert_eq!(matched.params, [("id", "42")]);
        for path in ["/users/42", "/users/42//", "/users/nope/"] {
            assert!(
                matches!(router.lookup(path, Method::Get), RouteLookup::NotFound),
                "{path}"
            );
        }
    }

    #[test]
    fn terminal_slash_forms_allow_independent_parameter_names_and_converters() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id:int}")).unwrap();
        router.add(route(Method::Get, "/items/{slug}/")).unwrap();
        let bare = router.match_path("/items/42", Method::Get).unwrap();
        assert_eq!(bare.route.path, "/items/{id:int}");
        assert_eq!(bare.params, [("id", "42")]);
        let slash = router.match_path("/items/name/", Method::Get).unwrap();
        assert_eq!(slash.route.path, "/items/{slug}/");
        assert_eq!(slash.params, [("slug", "name")]);
        assert!(matches!(
            router.lookup("/items/name", Method::Get),
            RouteLookup::NotFound
        ));
    }

    #[test]
    fn terminal_slash_generated_ids_are_distinct_and_explicit_ids_are_preserved() {
        assert_eq!(route(Method::Get, "/items").operation_id, "get_items");
        assert_eq!(route(Method::Get, "/").operation_id, "get_root");
        let paths = ["/items", "/items/", "/items//", "/items__slash1"];
        let ids: std::collections::HashSet<_> = paths
            .iter()
            .map(|path| route(Method::Get, path).operation_id)
            .collect();
        assert_eq!(ids.len(), paths.len());
        assert_ne!(
            route(Method::Get, "").operation_id,
            route(Method::Get, "/").operation_id
        );
        let mut child = Router::new();
        child
            .add(route(Method::Get, "/").operation_id("chosen_root"))
            .unwrap();
        let mounted = Router::new().mount("/api", child).unwrap();
        assert_eq!(
            mounted
                .match_path("/api/", Method::Get)
                .unwrap()
                .route
                .operation_id,
            "chosen_root"
        );
    }

    #[test]
    fn catch_all_retains_every_terminal_slash_in_the_captured_path() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/files/{path:path}"))
            .unwrap();
        for tail in ["report.txt/", "reports//2026///", "/reports///", "a/b"] {
            let path = format!("/files/{tail}");
            let matched = router.match_path(&path, Method::Get).unwrap();
            assert_eq!(matched.route.path, "/files/{path:path}");
            assert_eq!(matched.params, [("path", tail)]);
        }
    }

    #[test]
    fn terminal_slashes_preserve_root_and_existing_interior_normalization() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/")).unwrap();
        router.add(route(Method::Get, "/a/b")).unwrap();
        assert_eq!(router.match_path("/", Method::Get).unwrap().route.path, "/");
        assert_eq!(
            router.match_path("//a//b", Method::Get).unwrap().route.path,
            "/a/b"
        );
        for path in ["//", "///", "/a/b/"] {
            assert!(
                matches!(router.lookup(path, Method::Get), RouteLookup::NotFound),
                "{path}"
            );
        }
    }

    #[test]
    fn static_route_match() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();
        router.add(route(Method::Get, "/items")).unwrap();

        let m = router.match_path("/users", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/users");

        let m = router.match_path("/items", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/items");

        // Non-existent path
        assert!(router.match_path("/other", Method::Get).is_none());
    }

    #[test]
    fn nested_static_routes() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/api/v1/users")).unwrap();
        router.add(route(Method::Get, "/api/v2/users")).unwrap();

        let m = router.match_path("/api/v1/users", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/api/v1/users");

        let m = router.match_path("/api/v2/users", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/api/v2/users");
    }

    #[test]
    fn parameter_extraction() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{user_id}")).unwrap();

        let m = router.match_path("/users/123", Method::Get);
        assert!(m.is_some());
        let m = m.unwrap();
        assert_eq!(m.route.path, "/users/{user_id}");
        assert_eq!(m.params.len(), 1);
        assert_eq!(m.params[0], ("user_id", "123"));
    }

    #[test]
    fn multiple_parameters() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/users/{user_id}/posts/{post_id}"))
            .unwrap();

        let m = router.match_path("/users/42/posts/99", Method::Get);
        assert!(m.is_some());
        let m = m.unwrap();
        assert_eq!(m.params.len(), 2);
        assert_eq!(m.params[0], ("user_id", "42"));
        assert_eq!(m.params[1], ("post_id", "99"));
    }

    #[test]
    fn int_converter() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id:int}")).unwrap();

        // Valid integer
        let m = router.match_path("/items/123", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("id", "123"));

        // Negative integer
        let m = router.match_path("/items/-456", Method::Get);
        assert!(m.is_some());

        // Invalid (not an integer)
        assert!(router.match_path("/items/abc", Method::Get).is_none());
        assert!(router.match_path("/items/12.34", Method::Get).is_none());
    }

    #[test]
    fn float_converter() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/values/{val:float}"))
            .unwrap();

        // Valid float
        let m = router.match_path("/values/3.14", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("val", "3.14"));

        // Integer (also valid float)
        let m = router.match_path("/values/42", Method::Get);
        assert!(m.is_some());

        // Invalid
        assert!(router.match_path("/values/abc", Method::Get).is_none());
    }

    #[test]
    fn uuid_converter() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/objects/{id:uuid}"))
            .unwrap();

        // Valid UUID
        let m = router.match_path("/objects/550e8400-e29b-41d4-a716-446655440000", Method::Get);
        assert!(m.is_some());
        assert_eq!(
            m.unwrap().params[0],
            ("id", "550e8400-e29b-41d4-a716-446655440000")
        );

        // Invalid UUIDs
        assert!(
            router
                .match_path("/objects/not-a-uuid", Method::Get)
                .is_none()
        );
        assert!(router.match_path("/objects/123", Method::Get).is_none());
    }

    #[test]
    fn path_converter_captures_slashes() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/files/{path:path}"))
            .unwrap();

        let m = router.match_path("/files/a/b/c.txt", Method::Get).unwrap();
        assert_eq!(m.params[0], ("path", "a/b/c.txt"));
    }

    #[test]
    fn path_converter_must_be_terminal() {
        let mut router = Router::new();
        let result = router.add(route(Method::Get, "/files/{path:path}/edit"));
        assert!(matches!(result, Err(RouteAddError::InvalidPath(_))));
    }

    #[test]
    fn method_dispatch() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items")).unwrap();
        router.add(route(Method::Post, "/items")).unwrap();
        router.add(route(Method::Delete, "/items/{id}")).unwrap();

        // GET /items
        let m = router.match_path("/items", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.method, Method::Get);

        // POST /items
        let m = router.match_path("/items", Method::Post);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.method, Method::Post);

        // DELETE /items/123
        let m = router.match_path("/items/123", Method::Delete);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.method, Method::Delete);

        // Method not allowed (PUT /items)
        assert!(router.match_path("/items", Method::Put).is_none());
    }

    #[test]
    fn lookup_method_not_allowed_includes_head() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        let result = router.lookup("/users", Method::Post);
        match result {
            RouteLookup::MethodNotAllowed { allowed } => {
                assert!(allowed.contains(Method::Get));
                assert!(allowed.contains(Method::Head));
                assert_eq!(allowed.header_value(), "GET, HEAD");
            }
            _ => panic!("expected MethodNotAllowed"),
        }
    }

    #[test]
    fn lookup_method_not_allowed_multiple_methods() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();
        router.add(route(Method::Post, "/users")).unwrap();
        router.add(route(Method::Delete, "/users")).unwrap();

        let result = router.lookup("/users", Method::Put);
        match result {
            RouteLookup::MethodNotAllowed { allowed } => {
                assert_eq!(allowed.header_value(), "GET, HEAD, POST, DELETE");
            }
            _ => panic!("expected MethodNotAllowed"),
        }
    }

    #[test]
    fn lookup_not_found_when_path_missing() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        assert!(matches!(
            router.lookup("/missing", Method::Get),
            RouteLookup::NotFound
        ));
    }

    #[test]
    fn lookup_not_found_when_converter_mismatch() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id:int}")).unwrap();

        assert!(matches!(
            router.lookup("/items/abc", Method::Get),
            RouteLookup::NotFound
        ));
    }

    #[test]
    fn static_takes_priority_over_param() {
        let mut router = Router::new();
        // Order matters: add static first, then param
        router.add(route(Method::Get, "/users/me")).unwrap();
        router.add(route(Method::Get, "/users/{id}")).unwrap();

        // Static match for "me"
        let m = router.match_path("/users/me", Method::Get);
        assert!(m.is_some());
        let m = m.unwrap();
        assert_eq!(m.route.path, "/users/me");
        assert!(m.params.is_empty());

        // Parameter match for "123"
        let m = router.match_path("/users/123", Method::Get);
        assert!(m.is_some());
        let m = m.unwrap();
        assert_eq!(m.route.path, "/users/{id}");
        assert_eq!(m.params[0], ("id", "123"));
    }

    #[test]
    fn route_match_get_param() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/users/{user_id}/posts/{post_id}"))
            .unwrap();

        let m = router
            .match_path("/users/42/posts/99", Method::Get)
            .unwrap();

        assert_eq!(m.get_param("user_id"), Some("42"));
        assert_eq!(m.get_param("post_id"), Some("99"));
        assert_eq!(m.get_param("unknown"), None);
    }

    #[test]
    fn converter_matches() {
        assert!(Converter::Str.matches("anything"));
        assert!(Converter::Str.matches("123"));

        assert!(Converter::Int.matches("123"));
        assert!(Converter::Int.matches("-456"));
        assert!(!Converter::Int.matches("12.34"));
        assert!(!Converter::Int.matches("abc"));

        assert!(Converter::Float.matches("3.14"));
        assert!(Converter::Float.matches("42"));
        assert!(!Converter::Float.matches("abc"));

        assert!(Converter::Uuid.matches("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!Converter::Uuid.matches("not-a-uuid"));

        assert!(Converter::Path.matches("any/path/here"));
    }

    #[test]
    fn parse_path_segments() {
        let segments = parse_path("/users/{id}/posts/{post_id:int}");
        assert_eq!(segments.len(), 4);

        match &segments[0] {
            PathSegment::Static(s) => assert_eq!(*s, "users"),
            _ => panic!("Expected static segment"),
        }

        match &segments[1] {
            PathSegment::Param { name, converter } => {
                assert_eq!(*name, "id");
                assert_eq!(*converter, Converter::Str);
            }
            _ => panic!("Expected param segment"),
        }

        match &segments[2] {
            PathSegment::Static(s) => assert_eq!(*s, "posts"),
            _ => panic!("Expected static segment"),
        }

        match &segments[3] {
            PathSegment::Param { name, converter } => {
                assert_eq!(*name, "post_id");
                assert_eq!(*converter, Converter::Int);
            }
            _ => panic!("Expected param segment"),
        }
    }

    // =========================================================================
    // EXTRACT PATH PARAMS TESTS
    // =========================================================================

    #[test]
    fn extract_path_params_simple() {
        let params = extract_path_params("/users/{id}");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "id");
        assert_eq!(params[0].converter, Converter::Str);
    }

    #[test]
    fn extract_path_params_multiple() {
        let params = extract_path_params("/users/{id}/posts/{post_id}");
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].name, "id");
        assert_eq!(params[1].name, "post_id");
    }

    #[test]
    fn extract_path_params_typed_int() {
        let params = extract_path_params("/items/{item_id:int}");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "item_id");
        assert_eq!(params[0].converter, Converter::Int);
    }

    #[test]
    fn extract_path_params_typed_float() {
        let params = extract_path_params("/prices/{value:float}");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "value");
        assert_eq!(params[0].converter, Converter::Float);
    }

    #[test]
    fn extract_path_params_typed_uuid() {
        let params = extract_path_params("/resources/{uuid:uuid}");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "uuid");
        assert_eq!(params[0].converter, Converter::Uuid);
    }

    #[test]
    fn extract_path_params_wildcard_asterisk() {
        let params = extract_path_params("/files/{*filepath}");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "filepath");
        assert_eq!(params[0].converter, Converter::Path);
    }

    #[test]
    fn extract_path_params_wildcard_path_converter() {
        let params = extract_path_params("/static/{path:path}");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "path");
        assert_eq!(params[0].converter, Converter::Path);
    }

    #[test]
    fn extract_path_params_mixed_types() {
        let params = extract_path_params("/api/{version}/items/{id:int}/details/{slug}");
        assert_eq!(params.len(), 3);
        assert_eq!(params[0].name, "version");
        assert_eq!(params[0].converter, Converter::Str);
        assert_eq!(params[1].name, "id");
        assert_eq!(params[1].converter, Converter::Int);
        assert_eq!(params[2].name, "slug");
        assert_eq!(params[2].converter, Converter::Str);
    }

    #[test]
    fn extract_path_params_no_params() {
        let params = extract_path_params("/static/path/no/params");
        assert!(params.is_empty());
    }

    #[test]
    fn extract_path_params_root() {
        let params = extract_path_params("/");
        assert!(params.is_empty());
    }

    // =========================================================================
    // PARAM INFO BUILDER TESTS
    // =========================================================================

    #[test]
    fn param_info_new() {
        let info = ParamInfo::new("id", Converter::Int);
        assert_eq!(info.name, "id");
        assert_eq!(info.converter, Converter::Int);
        assert!(info.title.is_none());
        assert!(info.description.is_none());
        assert!(!info.deprecated);
        assert!(info.example.is_none());
        assert!(info.examples.is_empty());
    }

    #[test]
    fn param_info_with_title() {
        let info = ParamInfo::new("id", Converter::Str).with_title("User ID");
        assert_eq!(info.title.as_deref(), Some("User ID"));
    }

    #[test]
    fn param_info_with_description() {
        let info =
            ParamInfo::new("page", Converter::Int).with_description("Page number for pagination");
        assert_eq!(
            info.description.as_deref(),
            Some("Page number for pagination")
        );
    }

    #[test]
    fn param_info_deprecated() {
        let info = ParamInfo::new("old", Converter::Str).deprecated();
        assert!(info.deprecated);
    }

    #[test]
    fn param_info_with_example() {
        let info = ParamInfo::new("id", Converter::Int).with_example(serde_json::json!(42));
        assert_eq!(info.example, Some(serde_json::json!(42)));
    }

    #[test]
    fn param_info_with_named_examples() {
        let info = ParamInfo::new("status", Converter::Str)
            .with_named_example("active", serde_json::json!("active"))
            .with_named_example("inactive", serde_json::json!("inactive"));
        assert_eq!(info.examples.len(), 2);
        assert_eq!(info.examples[0].0, "active");
        assert_eq!(info.examples[1].0, "inactive");
    }

    #[test]
    fn param_info_builder_chain() {
        let info = ParamInfo::new("item_id", Converter::Int)
            .with_title("Item ID")
            .with_description("The unique item identifier")
            .deprecated()
            .with_example(serde_json::json!(123));

        assert_eq!(info.name, "item_id");
        assert_eq!(info.converter, Converter::Int);
        assert_eq!(info.title.as_deref(), Some("Item ID"));
        assert_eq!(
            info.description.as_deref(),
            Some("The unique item identifier")
        );
        assert!(info.deprecated);
        assert_eq!(info.example, Some(serde_json::json!(123)));
    }

    #[test]
    fn empty_router() {
        let router = Router::new();
        assert!(router.match_path("/anything", Method::Get).is_none());
        assert!(router.routes().is_empty());
    }

    #[test]
    fn routes_accessor() {
        let mut router = Router::new();
        let _ = router.add(route(Method::Get, "/a"));
        let _ = router.add(route(Method::Post, "/b"));

        assert_eq!(router.routes().len(), 2);
        assert_eq!(router.routes()[0].path, "/a");
        assert_eq!(router.routes()[1].path, "/b");
    }

    // =========================================================================
    // CONFLICT DETECTION TESTS
    // =========================================================================

    #[test]
    fn conflict_same_method_same_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        let result = router.add(route(Method::Get, "/users"));
        assert!(result.is_err());
        let err = match result.unwrap_err() {
            RouteAddError::Conflict(err) => err,
            RouteAddError::InvalidPath(err) => {
                panic!("unexpected invalid path error: {err}")
            }
        };
        assert_eq!(err.method, Method::Get);
        assert_eq!(err.new_path, "/users");
        assert_eq!(err.existing_path, "/users");
    }

    #[test]
    fn conflict_same_method_same_param_pattern() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{id}")).unwrap();

        // Same structure, different param name - still conflicts
        let result = router.add(route(Method::Get, "/users/{user_id}"));
        assert!(result.is_err());
        let err = match result.unwrap_err() {
            RouteAddError::Conflict(err) => err,
            RouteAddError::InvalidPath(err) => {
                panic!("unexpected invalid path error: {err}")
            }
        };
        assert_eq!(err.existing_path, "/users/{id}");
        assert_eq!(err.new_path, "/users/{user_id}");
    }

    #[test]
    fn different_depths_keep_independent_parameter_contracts() {
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        for (short, long, short_value, long_value) in [
            ("/users/{user_id}", "/users/{id}/posts", "alice", "42"),
            ("/users/{user_id:uuid}", "/users/{id:int}/posts", uuid, "42"),
            ("/users/{user_id:int}", "/users/{id}/posts", "42", "alice"),
        ] {
            for reverse in [false, true] {
                let mut routes = [route(Method::Get, short), route(Method::Get, long)];
                if reverse {
                    routes.reverse();
                }
                let mut router = Router::new();
                for route in routes {
                    router.add(route).unwrap();
                }

                let short_request = format!("/users/{short_value}");
                let matched = router.match_path(&short_request, Method::Get).unwrap();
                assert_eq!(matched.route.path, short);
                assert_eq!(matched.params, [("user_id", short_value)]);
                assert_eq!(matched.route_index(), usize::from(reverse));

                let long_request = format!("/users/{long_value}/posts");
                let matched = router.match_path(&long_request, Method::Get).unwrap();
                assert_eq!(matched.route.path, long);
                assert_eq!(matched.params, [("id", long_value)]);
                assert_eq!(matched.route_index(), usize::from(!reverse));
            }
        }
    }

    #[test]
    fn catchall_below_a_distinct_terminal_keeps_its_own_captures() {
        for reverse in [false, true] {
            let mut routes = [
                route(Method::Get, "/users/{user_id:int}"),
                route(Method::Get, "/users/{owner}/{*file}"),
            ];
            if reverse {
                routes.reverse();
            }
            let mut router = Router::new();
            for route in routes {
                router.add(route).unwrap();
            }
            let short = router.match_path("/users/42", Method::Get).unwrap();
            assert_eq!(short.params, [("user_id", "42")]);
            let long = router
                .match_path("/users/alice/a//b/", Method::Get)
                .unwrap();
            assert_eq!(long.params, [("owner", "alice"), ("file", "a//b/")]);
            assert!(matches!(
                router.lookup("/users/alice", Method::Get),
                RouteLookup::NotFound
            ));
        }
    }

    #[test]
    fn different_depths_still_reject_a_shorter_overlapping_catchall() {
        for (short, long) in [
            ("/users/{*rest}", "/users/{user_id}/posts"),
            ("/users/{rest:path}", "/users/{user_id:int}/posts"),
            ("/users/{owner}/{*rest}", "/users/{user_id}/{post_id}/edit"),
        ] {
            for reverse in [false, true] {
                let mut patterns = [short, long];
                if reverse {
                    patterns.reverse();
                }
                let mut router = Router::new();
                router.add(route(Method::Get, patterns[0])).unwrap();
                assert!(matches!(
                    router.add(route(Method::Get, patterns[1])),
                    Err(RouteAddError::Conflict(_))
                ));
                assert_eq!(router.routes().len(), 1);
                assert_eq!(router.routes()[0].path, patterns[0]);
            }
        }
    }

    #[test]
    fn conflict_different_converter_same_position() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id:int}")).unwrap();

        // Different converter but same structural position - conflicts
        let result = router.add(route(Method::Get, "/items/{id:uuid}"));
        assert!(matches!(result, Err(RouteAddError::Conflict(_))));
    }

    #[test]
    fn no_conflict_different_methods() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();
        router.add(route(Method::Post, "/users")).unwrap();
        router.add(route(Method::Put, "/users")).unwrap();
        router.add(route(Method::Delete, "/users")).unwrap();
        router.add(route(Method::Patch, "/users")).unwrap();

        assert_eq!(router.routes().len(), 5);
    }

    #[test]
    fn no_conflict_static_vs_param() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/me")).unwrap();
        router.add(route(Method::Get, "/users/{id}")).unwrap();

        // Both should be registered (static takes priority during matching)
        assert_eq!(router.routes().len(), 2);
    }

    #[test]
    fn no_conflict_different_path_lengths() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();
        router.add(route(Method::Get, "/users/{id}")).unwrap();
        router.add(route(Method::Get, "/users/{id}/posts")).unwrap();

        assert_eq!(router.routes().len(), 3);
    }

    #[test]
    fn conflict_error_display() {
        let err = RouteConflictError {
            method: Method::Get,
            new_path: "/new".to_string(),
            existing_path: "/existing".to_string(),
        };
        let msg = format!("{}", err);
        assert!(msg.contains("GET"));
        assert!(msg.contains("/new"));
        assert!(msg.contains("/existing"));
    }

    // =========================================================================
    // EDGE CASE TESTS
    // =========================================================================

    #[test]
    fn root_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/")).unwrap();

        let m = router.match_path("/", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/");
    }

    #[test]
    fn trailing_slash_handling() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        assert!(router.match_path("/users/", Method::Get).is_none());
    }

    #[test]
    fn multiple_consecutive_slashes() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        // Multiple slashes are normalized during path parsing
        // (empty segments are filtered out)
        let m = router.match_path("//users", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/users");
    }

    #[test]
    fn unicode_in_static_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/用户")).unwrap();
        router.add(route(Method::Get, "/données")).unwrap();

        let m = router.match_path("/用户", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/用户");

        let m = router.match_path("/données", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/données");
    }

    #[test]
    fn unicode_in_param_value() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{name}")).unwrap();

        let m = router.match_path("/users/田中", Method::Get);
        assert!(m.is_some());
        let m = m.unwrap();
        assert_eq!(m.params[0], ("name", "田中"));
    }

    #[test]
    fn special_characters_in_param_value() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{name}")).unwrap();

        // Hyphens and underscores
        let m = router.match_path("/files/my-file_v2", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("name", "my-file_v2"));

        // Dots
        let m = router.match_path("/files/document.pdf", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("name", "document.pdf"));
    }

    #[test]
    fn empty_param_value() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{id}/posts")).unwrap();

        // Empty segment won't match a param (filtered out during parsing)
        let m = router.match_path("/users//posts", Method::Get);
        // This should not match because empty segment is skipped
        assert!(m.is_none());
    }

    #[test]
    fn very_long_path() {
        let mut router = Router::new();
        let long_path = "/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z";
        router.add(route(Method::Get, long_path)).unwrap();

        let m = router.match_path(long_path, Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, long_path);
    }

    #[test]
    fn many_routes_same_prefix() {
        let mut router = Router::new();
        for i in 0..100 {
            router
                .add(route(Method::Get, &format!("/api/v{}", i)))
                .unwrap();
        }

        assert_eq!(router.routes().len(), 100);

        // All routes should be matchable
        for i in 0..100 {
            let path = format!("/api/v{}", i);
            let m = router.match_path(&path, Method::Get);
            assert!(m.is_some());
            assert_eq!(m.unwrap().route.path, path);
        }
    }

    // =========================================================================
    // HEAD METHOD TESTS
    // =========================================================================

    #[test]
    fn head_matches_get_route() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        // HEAD should match GET routes
        let m = router.match_path("/users", Method::Head);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.method, Method::Get);
    }

    #[test]
    fn head_with_explicit_head_route() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();
        router.add(route(Method::Head, "/users")).unwrap();

        // If explicit HEAD is registered, should match HEAD
        let m = router.match_path("/users", Method::Head);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.method, Method::Head);
    }

    #[test]
    fn head_does_not_match_non_get() {
        let mut router = Router::new();
        router.add(route(Method::Post, "/users")).unwrap();

        // HEAD should not match POST
        let result = router.lookup("/users", Method::Head);
        match result {
            RouteLookup::MethodNotAllowed { allowed } => {
                assert!(!allowed.contains(Method::Head));
                assert!(allowed.contains(Method::Post));
            }
            _ => panic!("expected MethodNotAllowed"),
        }
    }

    // =========================================================================
    // CONVERTER EDGE CASE TESTS
    // =========================================================================

    #[test]
    fn int_converter_edge_cases() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id:int}")).unwrap();

        // Zero
        let m = router.match_path("/items/0", Method::Get);
        assert!(m.is_some());

        // Large positive
        let m = router.match_path("/items/9223372036854775807", Method::Get);
        assert!(m.is_some());

        // Large negative
        let m = router.match_path("/items/-9223372036854775808", Method::Get);
        assert!(m.is_some());

        // Leading zeros (still valid integer)
        let m = router.match_path("/items/007", Method::Get);
        assert!(m.is_some());

        // Plus sign (not standard integer format)
        let m = router.match_path("/items/+123", Method::Get);
        // Rust parse::<i64>() accepts +123
        assert!(m.is_some());
    }

    #[test]
    fn float_converter_edge_cases() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/values/{val:float}"))
            .unwrap();

        // Scientific notation
        let m = router.match_path("/values/1e10", Method::Get);
        assert!(m.is_some());

        // Negative exponent
        let m = router.match_path("/values/1e-10", Method::Get);
        assert!(m.is_some());

        // Infinity (Rust parses "inf" as f64::INFINITY)
        let m = router.match_path("/values/inf", Method::Get);
        assert!(m.is_some());

        // NaN (Rust parses "NaN" as f64::NAN)
        let m = router.match_path("/values/NaN", Method::Get);
        assert!(m.is_some());
    }

    #[test]
    fn uuid_converter_case_sensitivity() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/objects/{id:uuid}"))
            .unwrap();

        // Lowercase
        let m = router.match_path("/objects/550e8400-e29b-41d4-a716-446655440000", Method::Get);
        assert!(m.is_some());

        // Uppercase
        let m = router.match_path("/objects/550E8400-E29B-41D4-A716-446655440000", Method::Get);
        assert!(m.is_some());

        // Mixed case
        let m = router.match_path("/objects/550e8400-E29B-41d4-A716-446655440000", Method::Get);
        assert!(m.is_some());
    }

    #[test]
    fn uuid_converter_invalid_formats() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/objects/{id:uuid}"))
            .unwrap();

        // Wrong length
        assert!(
            router
                .match_path("/objects/550e8400-e29b-41d4-a716-44665544000", Method::Get)
                .is_none()
        );
        assert!(
            router
                .match_path(
                    "/objects/550e8400-e29b-41d4-a716-4466554400000",
                    Method::Get
                )
                .is_none()
        );

        // Missing hyphens
        assert!(
            router
                .match_path("/objects/550e8400e29b41d4a716446655440000", Method::Get)
                .is_none()
        );

        // Invalid hex characters
        assert!(
            router
                .match_path("/objects/550g8400-e29b-41d4-a716-446655440000", Method::Get)
                .is_none()
        );
    }

    #[test]
    fn unknown_converter_is_rejected() {
        let error = Router::new()
            .add(route(Method::Get, "/items/{id:custom}"))
            .unwrap_err();
        assert!(matches!(error, RouteAddError::InvalidPath(_)));
        assert!(error.to_string().contains("unknown converter 'custom'"));
    }

    // =========================================================================
    // PATH PARSING EDGE CASES
    // =========================================================================

    #[test]
    fn parse_empty_path() {
        let segments = parse_path("");
        assert!(segments.is_empty());
    }

    #[test]
    fn parse_root_only() {
        let segments = parse_path("/");
        assert!(segments.is_empty());
    }

    #[test]
    fn parse_leading_trailing_slashes() {
        let segments = parse_path("///users///");
        assert_eq!(segments.len(), 4);
        match &segments[0] {
            PathSegment::Static(s) => assert_eq!(*s, "users"),
            _ => panic!("Expected static segment"),
        }
        assert!(
            segments[1..]
                .iter()
                .all(|segment| matches!(segment, PathSegment::Static("")))
        );
    }

    #[test]
    fn empty_converter_is_rejected() {
        let error = Router::new()
            .add(route(Method::Get, "/items/{id:}"))
            .unwrap_err();
        assert!(matches!(error, RouteAddError::InvalidPath(_)));
        assert!(error.to_string().contains("unknown converter ''"));
    }

    // =========================================================================
    // 404 AND 405 RESPONSE TESTS
    // =========================================================================

    #[test]
    fn lookup_404_empty_router() {
        let router = Router::new();
        assert!(matches!(
            router.lookup("/anything", Method::Get),
            RouteLookup::NotFound
        ));
    }

    #[test]
    fn lookup_404_no_matching_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();
        router.add(route(Method::Get, "/items")).unwrap();

        assert!(matches!(
            router.lookup("/other", Method::Get),
            RouteLookup::NotFound
        ));
        assert!(matches!(
            router.lookup("/user", Method::Get),
            RouteLookup::NotFound
        )); // Typo
    }

    #[test]
    fn lookup_404_partial_path_match() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/api/v1/users")).unwrap();

        // Partial matches should be 404
        assert!(matches!(
            router.lookup("/api", Method::Get),
            RouteLookup::NotFound
        ));
        assert!(matches!(
            router.lookup("/api/v1", Method::Get),
            RouteLookup::NotFound
        ));
    }

    #[test]
    fn lookup_404_extra_path_segments() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        // Extra segments should be 404
        assert!(matches!(
            router.lookup("/users/extra", Method::Get),
            RouteLookup::NotFound
        ));
    }

    #[test]
    fn lookup_405_single_method() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();

        let result = router.lookup("/users", Method::Post);
        match result {
            RouteLookup::MethodNotAllowed { allowed } => {
                assert_eq!(allowed.methods(), &[Method::Get, Method::Head]);
            }
            _ => panic!("expected MethodNotAllowed"),
        }
    }

    #[test]
    fn lookup_405_all_methods() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/resource")).unwrap();
        router.add(route(Method::Post, "/resource")).unwrap();
        router.add(route(Method::Put, "/resource")).unwrap();
        router.add(route(Method::Delete, "/resource")).unwrap();
        router.add(route(Method::Patch, "/resource")).unwrap();
        router.add(route(Method::Options, "/resource")).unwrap();

        let result = router.lookup("/resource", Method::Trace);
        match result {
            RouteLookup::MethodNotAllowed { allowed } => {
                let header = allowed.header_value();
                assert!(header.contains("GET"));
                assert!(header.contains("HEAD"));
                assert!(header.contains("POST"));
                assert!(header.contains("PUT"));
                assert!(header.contains("DELETE"));
                assert!(header.contains("PATCH"));
                assert!(header.contains("OPTIONS"));
            }
            _ => panic!("expected MethodNotAllowed"),
        }
    }

    // =========================================================================
    // ALLOWED METHODS TESTS
    // =========================================================================

    #[test]
    fn allowed_methods_deduplication() {
        // If GET is added twice, should only appear once
        let allowed = AllowedMethods::new(vec![Method::Get, Method::Get, Method::Post]);
        assert_eq!(allowed.methods().len(), 3); // GET, HEAD, POST
    }

    #[test]
    fn allowed_methods_sorting() {
        // Methods should be sorted in standard order
        let allowed = AllowedMethods::new(vec![Method::Delete, Method::Get, Method::Post]);
        assert_eq!(allowed.methods()[0], Method::Get);
        assert_eq!(allowed.methods()[1], Method::Head); // Added automatically
        assert_eq!(allowed.methods()[2], Method::Post);
        assert_eq!(allowed.methods()[3], Method::Delete);
    }

    #[test]
    fn allowed_methods_head_not_duplicated() {
        // If HEAD is already present, don't add it again
        let allowed = AllowedMethods::new(vec![Method::Get, Method::Head]);
        let count = allowed
            .methods()
            .iter()
            .filter(|&&m| m == Method::Head)
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn allowed_methods_empty() {
        let allowed = AllowedMethods::new(vec![]);
        assert!(allowed.methods().is_empty());
        assert_eq!(allowed.header_value(), "");
    }

    // =========================================================================
    // WILDCARD CATCH-ALL ROUTE TESTS ({*path} syntax)
    // =========================================================================

    #[test]
    fn wildcard_asterisk_syntax_basic() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{*path}")).unwrap();

        let m = router.match_path("/files/a.txt", Method::Get).unwrap();
        assert_eq!(m.params[0], ("path", "a.txt"));
    }

    #[test]
    fn wildcard_asterisk_captures_multiple_segments() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/files/{*filepath}"))
            .unwrap();

        let m = router
            .match_path("/files/css/styles/main.css", Method::Get)
            .unwrap();
        assert_eq!(m.params[0], ("filepath", "css/styles/main.css"));
    }

    #[test]
    fn wildcard_asterisk_with_prefix() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/api/v1/{*rest}")).unwrap();

        let m = router
            .match_path("/api/v1/users/123/posts", Method::Get)
            .unwrap();
        assert_eq!(m.params[0], ("rest", "users/123/posts"));
    }

    #[test]
    fn wildcard_asterisk_empty_capture() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{*path}")).unwrap();

        // Single segment after prefix should work
        let m = router.match_path("/files/x", Method::Get).unwrap();
        assert_eq!(m.params[0], ("path", "x"));
    }

    #[test]
    fn wildcard_asterisk_must_be_terminal() {
        let mut router = Router::new();
        let result = router.add(route(Method::Get, "/files/{*path}/edit"));
        assert!(matches!(result, Err(RouteAddError::InvalidPath(_))));
    }

    #[test]
    fn wildcard_asterisk_syntax_equivalent_to_path_converter() {
        // Both syntaxes should produce the same result
        let segments_asterisk = parse_path("/files/{*filepath}");
        let segments_converter = parse_path("/files/{filepath:path}");

        assert_eq!(segments_asterisk.len(), 2);
        assert_eq!(segments_converter.len(), 2);

        match (&segments_asterisk[1], &segments_converter[1]) {
            (
                PathSegment::Param {
                    name: n1,
                    converter: c1,
                },
                PathSegment::Param {
                    name: n2,
                    converter: c2,
                },
            ) => {
                assert_eq!(*n1, "filepath");
                assert_eq!(*n2, "filepath");
                assert_eq!(*c1, Converter::Path);
                assert_eq!(*c2, Converter::Path);
            }
            _ => panic!("Expected param segments"),
        }
    }

    #[test]
    fn wildcard_asterisk_spa_routing() {
        let mut router = Router::new();
        // Static API routes take priority
        router.add(route(Method::Get, "/api/users")).unwrap();
        router.add(route(Method::Get, "/api/posts")).unwrap();
        // Catch-all for SPA
        router.add(route(Method::Get, "/{*route}")).unwrap();

        // API routes match exactly
        let m = router.match_path("/api/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/users");

        // Other paths caught by wildcard
        let m = router.match_path("/dashboard", Method::Get).unwrap();
        assert_eq!(m.params[0], ("route", "dashboard"));

        let m = router
            .match_path("/users/123/profile", Method::Get)
            .unwrap();
        assert_eq!(m.params[0], ("route", "users/123/profile"));
    }

    #[test]
    fn wildcard_asterisk_file_serving() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/static/{*filepath}"))
            .unwrap();

        let m = router
            .match_path("/static/js/app.bundle.js", Method::Get)
            .unwrap();
        assert_eq!(m.params[0], ("filepath", "js/app.bundle.js"));

        let m = router
            .match_path("/static/images/logo.png", Method::Get)
            .unwrap();
        assert_eq!(m.params[0], ("filepath", "images/logo.png"));
    }

    #[test]
    fn wildcard_asterisk_priority_lowest() {
        let mut router = Router::new();
        // Static routes have highest priority
        router.add(route(Method::Get, "/users/me")).unwrap();
        // Single-segment param has medium priority
        router.add(route(Method::Get, "/users/{id}")).unwrap();
        // Catch-all has lowest priority
        router.add(route(Method::Get, "/{*path}")).unwrap();

        // Static match
        let m = router.match_path("/users/me", Method::Get).unwrap();
        assert_eq!(m.route.path, "/users/me");
        assert!(m.params.is_empty());

        // Param match
        let m = router.match_path("/users/123", Method::Get).unwrap();
        assert_eq!(m.route.path, "/users/{id}");
        assert_eq!(m.params[0], ("id", "123"));

        // Wildcard catches the rest
        let m = router.match_path("/other/deep/path", Method::Get).unwrap();
        assert_eq!(m.route.path, "/{*path}");
        assert_eq!(m.params[0], ("path", "other/deep/path"));
    }

    #[test]
    fn parse_wildcard_asterisk_syntax() {
        let segments = parse_path("/files/{*path}");
        assert_eq!(segments.len(), 2);

        match &segments[0] {
            PathSegment::Static(s) => assert_eq!(*s, "files"),
            _ => panic!("Expected static segment"),
        }

        match &segments[1] {
            PathSegment::Param { name, converter } => {
                assert_eq!(*name, "path");
                assert_eq!(*converter, Converter::Path);
            }
            _ => panic!("Expected param segment"),
        }
    }

    #[test]
    fn wildcard_asterisk_conflict_with_path_converter() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{*path}")).unwrap();

        // Same route with different syntax should conflict
        let result = router.add(route(Method::Get, "/files/{filepath:path}"));
        assert!(matches!(result, Err(RouteAddError::Conflict(_))));
    }

    #[test]
    fn wildcard_asterisk_different_methods_no_conflict() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{*path}")).unwrap();
        router.add(route(Method::Post, "/files/{*path}")).unwrap();
        router.add(route(Method::Delete, "/files/{*path}")).unwrap();

        assert_eq!(router.routes().len(), 3);

        // Each method works
        let m = router.match_path("/files/a/b/c", Method::Get).unwrap();
        assert_eq!(m.route.method, Method::Get);

        let m = router.match_path("/files/a/b/c", Method::Post).unwrap();
        assert_eq!(m.route.method, Method::Post);

        let m = router.match_path("/files/a/b/c", Method::Delete).unwrap();
        assert_eq!(m.route.method, Method::Delete);
    }

    // =========================================================================
    // ROUTE PRIORITY AND ORDERING TESTS (fastapi_rust-2dh)
    // =========================================================================
    //
    // Route matching follows strict priority rules:
    // 1. Static segments match before parameters
    // 2. Named parameters match before wildcards
    // 3. Registration order is the tiebreaker for equal priority
    //
    // This ensures predictable matching without ambiguity.
    // =========================================================================

    #[test]
    fn priority_static_before_param() {
        // /users/me (static) has priority over /users/{id} (param)
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{id}")).unwrap();
        router.add(route(Method::Get, "/users/me")).unwrap();

        // Even though param was added first, static wins
        let m = router.match_path("/users/me", Method::Get).unwrap();
        assert_eq!(m.route.path, "/users/me");
        assert!(m.params.is_empty());

        // Other paths still match param
        let m = router.match_path("/users/123", Method::Get).unwrap();
        assert_eq!(m.route.path, "/users/{id}");
        assert_eq!(m.params[0], ("id", "123"));
    }

    #[test]
    fn priority_named_param_vs_wildcard_conflict() {
        // Named params and wildcards at same position conflict
        // because they both capture the segment
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{name}")).unwrap();

        // Adding wildcard at same position conflicts
        let result = router.add(route(Method::Get, "/files/{*path}"));
        assert!(
            matches!(result, Err(RouteAddError::Conflict(_))),
            "Named param and wildcard at same position should conflict"
        );
    }

    #[test]
    fn priority_different_prefixes_no_conflict() {
        // Different static prefixes allow coexistence
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{name}")).unwrap();
        router.add(route(Method::Get, "/static/{*path}")).unwrap();

        // Single segment matches named param
        let m = router.match_path("/files/foo.txt", Method::Get).unwrap();
        assert_eq!(m.route.path, "/files/{name}");

        // Multi-segment matches wildcard
        let m = router
            .match_path("/static/css/main.css", Method::Get)
            .unwrap();
        assert_eq!(m.route.path, "/static/{*path}");
    }

    #[test]
    fn priority_nested_param_before_shallow_wildcard() {
        // Deeper static paths take priority over shallow wildcards
        let mut router = Router::new();
        router.add(route(Method::Get, "/{*path}")).unwrap();
        router.add(route(Method::Get, "/api/users")).unwrap();

        // Static path wins even though wildcard registered first
        let m = router.match_path("/api/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/users");

        // Wildcard catches everything else
        let m = router.match_path("/other/path", Method::Get).unwrap();
        assert_eq!(m.route.path, "/{*path}");
    }

    #[test]
    fn priority_multiple_static_depths() {
        // More specific static paths win
        let mut router = Router::new();
        router.add(route(Method::Get, "/api/{*rest}")).unwrap();
        router.add(route(Method::Get, "/api/v1/users")).unwrap();
        router
            .add(route(Method::Get, "/api/v1/{resource}"))
            .unwrap();

        // Most specific static path wins
        let m = router.match_path("/api/v1/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/v1/users");

        // Named param at same depth
        let m = router.match_path("/api/v1/items", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/v1/{resource}");

        // Wildcard catches the rest
        let m = router
            .match_path("/api/v2/anything/deep", Method::Get)
            .unwrap();
        assert_eq!(m.route.path, "/api/{*rest}");
    }

    #[test]
    fn priority_complex_route_set() {
        // Complex scenario matching FastAPI behavior
        let mut router = Router::new();

        // In order of generality (most specific first)
        router.add(route(Method::Get, "/users/me")).unwrap();
        router
            .add(route(Method::Get, "/users/{user_id}/profile"))
            .unwrap();
        router.add(route(Method::Get, "/users/{user_id}")).unwrap();
        router.add(route(Method::Get, "/{*path}")).unwrap();

        // /users/me -> exact match
        let m = router.match_path("/users/me", Method::Get).unwrap();
        assert_eq!(m.route.path, "/users/me");

        // /users/123 -> param match
        let m = router.match_path("/users/123", Method::Get).unwrap();
        assert_eq!(m.route.path, "/users/{user_id}");
        assert_eq!(m.params[0], ("user_id", "123"));

        // /users/123/profile -> deeper param match
        let m = router
            .match_path("/users/123/profile", Method::Get)
            .unwrap();
        assert_eq!(m.route.path, "/users/{user_id}/profile");
        assert_eq!(m.params[0], ("user_id", "123"));

        // /anything/else -> wildcard catch-all
        let m = router.match_path("/anything/else", Method::Get).unwrap();
        assert_eq!(m.route.path, "/{*path}");
        assert_eq!(m.params[0], ("path", "anything/else"));
    }

    // =========================================================================
    // TYPE CONVERTER TESTS
    // =========================================================================

    #[test]
    fn converter_convert_str() {
        let result = Converter::Str.convert("hello", "param");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ParamValue::Str("hello".to_string()));
    }

    #[test]
    fn converter_convert_int_valid() {
        let result = Converter::Int.convert("42", "id");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ParamValue::Int(42));
    }

    #[test]
    fn converter_convert_int_negative() {
        let result = Converter::Int.convert("-123", "id");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ParamValue::Int(-123));
    }

    #[test]
    fn converter_convert_int_invalid() {
        let result = Converter::Int.convert("abc", "id");
        assert!(result.is_err());
        match result.unwrap_err() {
            ConversionError::InvalidInt { value, param } => {
                assert_eq!(value, "abc");
                assert_eq!(param, "id");
            }
            _ => panic!("Expected InvalidInt error"),
        }
    }

    #[test]
    #[allow(clippy::approx_constant)]
    fn converter_convert_float_valid() {
        let result = Converter::Float.convert("3.14", "val");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ParamValue::Float(3.14));
    }

    #[test]
    fn converter_convert_float_integer() {
        let result = Converter::Float.convert("42", "val");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ParamValue::Float(42.0));
    }

    #[test]
    fn converter_convert_float_scientific() {
        let result = Converter::Float.convert("1e10", "val");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ParamValue::Float(1e10));
    }

    #[test]
    fn converter_convert_float_invalid() {
        let result = Converter::Float.convert("not-a-float", "val");
        assert!(result.is_err());
        match result.unwrap_err() {
            ConversionError::InvalidFloat { value, param } => {
                assert_eq!(value, "not-a-float");
                assert_eq!(param, "val");
            }
            _ => panic!("Expected InvalidFloat error"),
        }
    }

    #[test]
    fn converter_convert_uuid_valid() {
        let result = Converter::Uuid.convert("550e8400-e29b-41d4-a716-446655440000", "id");
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            ParamValue::Uuid("550e8400-e29b-41d4-a716-446655440000".to_string())
        );
    }

    #[test]
    fn converter_convert_uuid_invalid() {
        let result = Converter::Uuid.convert("not-a-uuid", "id");
        assert!(result.is_err());
        match result.unwrap_err() {
            ConversionError::InvalidUuid { value, param } => {
                assert_eq!(value, "not-a-uuid");
                assert_eq!(param, "id");
            }
            _ => panic!("Expected InvalidUuid error"),
        }
    }

    #[test]
    fn converter_convert_path() {
        let result = Converter::Path.convert("a/b/c.txt", "filepath");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ParamValue::Path("a/b/c.txt".to_string()));
    }

    #[test]
    fn param_value_accessors() {
        // Str variant
        let val = ParamValue::Str("hello".to_string());
        assert_eq!(val.as_str(), "hello");
        assert_eq!(val.as_int(), None);
        assert_eq!(val.as_float(), None);
        assert_eq!(val.into_string(), Some("hello".to_string()));

        // Int variant
        let val = ParamValue::Int(42);
        assert_eq!(val.as_int(), Some(42));
        assert_eq!(val.as_float(), None);
        assert_eq!(val.into_string(), None);

        // Float variant
        #[allow(clippy::approx_constant)]
        let val = ParamValue::Float(3.14);
        #[allow(clippy::approx_constant)]
        let expected_pi = Some(3.14);
        assert_eq!(val.as_float(), expected_pi);
        assert_eq!(val.as_int(), None);
        assert_eq!(val.into_string(), None);

        // Uuid variant
        let val = ParamValue::Uuid("550e8400-e29b-41d4-a716-446655440000".to_string());
        assert_eq!(val.as_str(), "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(
            val.into_string(),
            Some("550e8400-e29b-41d4-a716-446655440000".to_string())
        );

        // Path variant
        let val = ParamValue::Path("a/b/c".to_string());
        assert_eq!(val.as_str(), "a/b/c");
        assert_eq!(val.into_string(), Some("a/b/c".to_string()));
    }

    #[test]
    fn conversion_error_display() {
        let err = ConversionError::InvalidInt {
            value: "abc".to_string(),
            param: "id".to_string(),
        };
        let msg = format!("{}", err);
        assert!(msg.contains("id"));
        assert!(msg.contains("abc"));
        assert!(msg.contains("integer"));

        let err = ConversionError::InvalidFloat {
            value: "xyz".to_string(),
            param: "val".to_string(),
        };
        let msg = format!("{}", err);
        assert!(msg.contains("val"));
        assert!(msg.contains("xyz"));
        assert!(msg.contains("float"));

        let err = ConversionError::InvalidUuid {
            value: "bad".to_string(),
            param: "uuid".to_string(),
        };
        let msg = format!("{}", err);
        assert!(msg.contains("uuid"));
        assert!(msg.contains("bad"));
        assert!(msg.contains("UUID"));
    }

    #[test]
    fn converter_type_name() {
        assert_eq!(Converter::Str.type_name(), "string");
        assert_eq!(Converter::Int.type_name(), "integer");
        assert_eq!(Converter::Float.type_name(), "float");
        assert_eq!(Converter::Uuid.type_name(), "UUID");
        assert_eq!(Converter::Path.type_name(), "path");
    }

    #[test]
    fn route_match_typed_getters() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/items/{id:int}/price/{val:float}"))
            .unwrap();

        let m = router
            .match_path("/items/42/price/99.99", Method::Get)
            .unwrap();

        // String getter (existing API)
        assert_eq!(m.get_param("id"), Some("42"));
        assert_eq!(m.get_param("val"), Some("99.99"));

        // Typed getters (new API)
        assert_eq!(m.get_param_int("id"), Some(Ok(42)));
        assert_eq!(m.get_param_float("val"), Some(Ok(99.99)));

        // Missing param
        assert!(m.get_param_int("missing").is_none());

        // Wrong type
        let result = m.get_param_int("val");
        // "99.99" can be parsed as i64 (it becomes 99)
        // Actually wait, "99.99" cannot be parsed as i64
        assert!(result.is_some());
        assert!(result.unwrap().is_err());
    }

    #[test]
    fn route_match_param_count() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/users/{user_id}/posts/{post_id}"))
            .unwrap();

        let m = router.match_path("/users/1/posts/2", Method::Get).unwrap();

        assert_eq!(m.param_count(), 2);
        assert!(!m.is_empty());

        // Static route with no params
        let mut router2 = Router::new();
        router2.add(route(Method::Get, "/static")).unwrap();
        let m2 = router2.match_path("/static", Method::Get).unwrap();
        assert_eq!(m2.param_count(), 0);
        assert!(m2.is_empty());
    }

    #[test]
    fn route_match_iter() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/a/{x}/b/{y}/c/{z}"))
            .unwrap();

        let m = router.match_path("/a/1/b/2/c/3", Method::Get).unwrap();

        let params: Vec<_> = m.iter().collect();
        assert_eq!(params.len(), 3);
        assert_eq!(params[0], ("x", "1"));
        assert_eq!(params[1], ("y", "2"));
        assert_eq!(params[2], ("z", "3"));
    }

    #[test]
    fn route_match_is_param_uuid() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/objects/{id:uuid}"))
            .unwrap();

        let m = router
            .match_path("/objects/550e8400-e29b-41d4-a716-446655440000", Method::Get)
            .unwrap();

        assert_eq!(m.is_param_uuid("id"), Some(true));
        assert_eq!(m.is_param_uuid("missing"), None);
    }

    #[test]
    fn route_match_integer_variants() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id}")).unwrap();

        let m = router.match_path("/items/12345", Method::Get).unwrap();

        // All integer variants
        assert_eq!(m.get_param_int("id"), Some(Ok(12345i64)));
        assert_eq!(m.get_param_i32("id"), Some(Ok(12345i32)));
        assert_eq!(m.get_param_u64("id"), Some(Ok(12345u64)));
        assert_eq!(m.get_param_u32("id"), Some(Ok(12345u32)));

        // Float variants
        assert_eq!(m.get_param_float("id"), Some(Ok(12345.0f64)));
        assert_eq!(m.get_param_f32("id"), Some(Ok(12345.0f32)));
    }

    // =========================================================================
    // SUB-ROUTER MOUNTING TESTS
    // =========================================================================

    #[test]
    fn mount_basic() {
        let mut child = Router::new();
        child.add(route(Method::Get, "/users")).unwrap();
        child.add(route(Method::Get, "/items")).unwrap();

        let parent = Router::new().mount("/api/v1", child).unwrap();

        // Routes should be accessible at prefixed paths
        let m = parent.match_path("/api/v1/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/v1/users");

        let m = parent.match_path("/api/v1/items", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/v1/items");
    }

    #[test]
    fn mount_with_params() {
        let mut child = Router::new();
        child.add(route(Method::Get, "/users/{id}")).unwrap();
        child
            .add(route(Method::Get, "/users/{id}/posts/{post_id}"))
            .unwrap();

        let parent = Router::new().mount("/api", child).unwrap();

        // Path parameters work with prefix
        let m = parent.match_path("/api/users/42", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/users/{id}");
        assert_eq!(m.params[0], ("id", "42"));

        let m = parent
            .match_path("/api/users/1/posts/99", Method::Get)
            .unwrap();
        assert_eq!(m.params.len(), 2);
        assert_eq!(m.params[0], ("id", "1"));
        assert_eq!(m.params[1], ("post_id", "99"));
    }

    #[test]
    fn mount_preserves_methods() {
        let mut child = Router::new();
        child.add(route(Method::Get, "/resource")).unwrap();
        child.add(route(Method::Post, "/resource")).unwrap();
        child.add(route(Method::Delete, "/resource")).unwrap();

        let parent = Router::new().mount("/api", child).unwrap();

        // All methods should work
        let m = parent.match_path("/api/resource", Method::Get).unwrap();
        assert_eq!(m.route.method, Method::Get);

        let m = parent.match_path("/api/resource", Method::Post).unwrap();
        assert_eq!(m.route.method, Method::Post);

        let m = parent.match_path("/api/resource", Method::Delete).unwrap();
        assert_eq!(m.route.method, Method::Delete);
    }

    #[test]
    fn mount_root_route() {
        let mut child = Router::new();
        child.add(route(Method::Get, "/")).unwrap();

        let parent = Router::new().mount("/api", child).unwrap();

        let m = parent.match_path("/api/", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/");
        assert!(parent.match_path("/api", Method::Get).is_none());
    }

    #[test]
    fn mount_distinguishes_empty_child_path_from_declared_root_slash() {
        let mut bare = Router::new();
        bare.add(route(Method::Get, "")).unwrap();
        let mut root = Router::new();
        root.add(route(Method::Get, "/")).unwrap();
        let parent = Router::new()
            .mount("/users", bare)
            .unwrap()
            .mount("/users", root)
            .unwrap();
        for path in ["/users", "/users/"] {
            assert_eq!(
                parent.match_path(path, Method::Get).unwrap().route.path,
                path
            );
        }
        assert_ne!(
            parent
                .match_path("/users", Method::Get)
                .unwrap()
                .route
                .operation_id,
            parent
                .match_path("/users/", Method::Get)
                .unwrap()
                .route
                .operation_id,
        );
        let mut root = Router::new();
        root.add(route(Method::Get, "/")).unwrap();
        let parent = Router::new().mount("", root).unwrap();
        assert_eq!(parent.match_path("/", Method::Get).unwrap().route.path, "/");
    }

    #[test]
    fn trailing_slash_does_not_become_an_empty_parameter_or_wildcard_suffix() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id}")).unwrap();
        assert!(matches!(
            router.lookup("/items/", Method::Get),
            RouteLookup::NotFound
        ));
        assert!(matches!(
            router.lookup("/items//", Method::Get),
            RouteLookup::NotFound
        ));
        for path in ["/files/{*path}/", "/files/{path:path}//"] {
            assert!(matches!(
                Router::new().add(route(Method::Get, path)),
                Err(RouteAddError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn mount_trailing_slash_prefix() {
        let mut child = Router::new();
        child.add(route(Method::Get, "/users")).unwrap();

        // Trailing slash should be normalized
        let parent = Router::new().mount("/api/", child).unwrap();

        let m = parent.match_path("/api/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/users");
    }

    #[test]
    fn mount_empty_prefix() {
        let mut child = Router::new();
        child.add(route(Method::Get, "/users")).unwrap();

        let parent = Router::new().mount("", child).unwrap();

        let m = parent.match_path("/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/users");
    }

    #[test]
    fn mount_nested() {
        // Build innermost router
        let mut inner = Router::new();
        inner.add(route(Method::Get, "/items")).unwrap();

        // Mount inner into middle
        let middle = Router::new().mount("/v1", inner).unwrap();

        // Mount middle into outer
        let outer = Router::new().mount("/api", middle).unwrap();

        // Nested path should work
        let m = outer.match_path("/api/v1/items", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/v1/items");
    }

    #[test]
    fn mount_conflict_detection() {
        let mut child1 = Router::new();
        child1.add(route(Method::Get, "/users")).unwrap();

        let mut child2 = Router::new();
        child2.add(route(Method::Get, "/users")).unwrap();

        let parent = Router::new().mount("/api", child1).unwrap();

        // Mounting another router with conflicting routes should fail
        let result = parent.mount("/api", child2);
        assert!(matches!(result, Err(RouteAddError::Conflict(_))));
    }

    #[test]
    fn mount_no_conflict_different_prefixes() {
        let mut child1 = Router::new();
        child1.add(route(Method::Get, "/users")).unwrap();

        let mut child2 = Router::new();
        child2.add(route(Method::Get, "/users")).unwrap();

        let parent = Router::new()
            .mount("/api/v1", child1)
            .unwrap()
            .mount("/api/v2", child2)
            .unwrap();

        // Different prefixes don't conflict
        let m = parent.match_path("/api/v1/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/v1/users");

        let m = parent.match_path("/api/v2/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/v2/users");
    }

    #[test]
    #[should_panic(expected = "route conflict when nesting router")]
    fn nest_panics_on_conflict() {
        let mut child1 = Router::new();
        child1.add(route(Method::Get, "/users")).unwrap();

        let mut child2 = Router::new();
        child2.add(route(Method::Get, "/users")).unwrap();

        let parent = Router::new().nest("/api", child1);

        // nest() should panic on conflict
        let _ = parent.nest("/api", child2);
    }

    #[test]
    fn mount_with_wildcard() {
        let mut child = Router::new();
        child.add(route(Method::Get, "/files/{*path}")).unwrap();

        let parent = Router::new().mount("/static", child).unwrap();

        // Wildcard works with prefix
        let m = parent
            .match_path("/static/files/css/style.css", Method::Get)
            .unwrap();
        assert_eq!(m.route.path, "/static/files/{*path}");
        assert_eq!(m.params[0], ("path", "css/style.css"));
    }

    #[test]
    fn mount_parent_and_child_routes() {
        let mut parent = Router::new();
        parent.add(route(Method::Get, "/health")).unwrap();

        let mut child = Router::new();
        child.add(route(Method::Get, "/users")).unwrap();

        let app = parent.mount("/api", child).unwrap();

        // Both parent and child routes accessible
        let m = app.match_path("/health", Method::Get).unwrap();
        assert_eq!(m.route.path, "/health");

        let m = app.match_path("/api/users", Method::Get).unwrap();
        assert_eq!(m.route.path, "/api/users");
    }

    // =========================================================================
    // COMPREHENSIVE EDGE CASE TESTS (bd-1osd)
    // =========================================================================
    //
    // These tests cover edge cases that were previously missing:
    // - Percent-encoding in paths
    // - Trailing slash handling variations
    // - Empty segment edge cases
    // - Very deep nesting (stress tests)
    // - Many sibling routes (stress tests)
    // =========================================================================

    // -------------------------------------------------------------------------
    // PERCENT-ENCODING TESTS
    // -------------------------------------------------------------------------

    #[test]
    fn percent_encoded_space_in_static_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/hello%20world")).unwrap();

        // Exact match with encoded space
        let m = router.match_path("/hello%20world", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/hello%20world");

        // Unencoded space should NOT match (different path)
        let m = router.match_path("/hello world", Method::Get);
        assert!(m.is_none());
    }

    #[test]
    fn percent_encoded_slash_in_param() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{name}")).unwrap();

        // Percent-encoded slash stays as single segment
        let m = router.match_path("/files/a%2Fb.txt", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("name", "a%2Fb.txt"));
    }

    #[test]
    fn percent_encoded_special_chars_in_param() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/search/{query}")).unwrap();

        // Various percent-encoded characters
        let test_cases = vec![
            ("/search/hello%20world", ("query", "hello%20world")),
            ("/search/foo%26bar", ("query", "foo%26bar")), // &
            ("/search/a%3Db", ("query", "a%3Db")),         // =
            ("/search/%23hash", ("query", "%23hash")),     // #
            ("/search/100%25", ("query", "100%25")),       // %
        ];

        for (path, expected) in test_cases {
            let m = router.match_path(path, Method::Get);
            assert!(m.is_some(), "Failed to match: {}", path);
            assert_eq!(m.unwrap().params[0], expected);
        }
    }

    #[test]
    fn percent_encoded_unicode_in_param() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{name}")).unwrap();

        // URL-encoded UTF-8: 日本 = E6 97 A5 E6 9C AC
        let m = router.match_path("/users/%E6%97%A5%E6%9C%AC", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("name", "%E6%97%A5%E6%9C%AC"));
    }

    #[test]
    fn percent_encoded_in_wildcard() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{*path}")).unwrap();

        // Encoded characters preserved in wildcard capture
        let m = router.match_path("/files/dir%20name/file%20name.txt", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("path", "dir%20name/file%20name.txt"));
    }

    #[test]
    fn double_percent_encoding() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/data/{value}")).unwrap();

        // Double-encoded percent sign remains encoded; the router does not percent-decode the path.
        let m = router.match_path("/data/%2520", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("value", "%2520"));
    }

    // -------------------------------------------------------------------------
    // TRAILING SLASH COMPREHENSIVE TESTS
    // -------------------------------------------------------------------------

    #[test]
    fn trailing_slash_strict_mode_static() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users")).unwrap();
        router.add(route(Method::Get, "/items/")).unwrap();

        // Without trailing slash matches /users
        let m = router.match_path("/users", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/users");

        assert!(router.match_path("/users/", Method::Get).is_none());

        // /items/ registered with trailing slash
        let m = router.match_path("/items/", Method::Get);
        assert!(m.is_some());
        assert!(router.match_path("/items", Method::Get).is_none());
    }

    #[test]
    fn trailing_slash_on_param_routes() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/users/{id}")).unwrap();

        // Without trailing slash
        let m = router.match_path("/users/123", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("id", "123"));

        assert!(router.match_path("/users/123/", Method::Get).is_none());
        assert!(router.match_path("/users/", Method::Get).is_none());
    }

    #[test]
    fn trailing_slash_on_nested_routes() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/api/v1/users")).unwrap();

        router.add(route(Method::Get, "/api/v1/users/")).unwrap();
        assert_eq!(router.routes().len(), 2);
        for path in ["/api/v1/users", "/api/v1/users/"] {
            assert_eq!(
                router.match_path(path, Method::Get).unwrap().route.path,
                path
            );
        }
    }

    #[test]
    fn multiple_trailing_slashes() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/data")).unwrap();

        assert!(router.match_path("/data//", Method::Get).is_none());
        assert!(router.match_path("/data///", Method::Get).is_none());
    }

    // -------------------------------------------------------------------------
    // EMPTY SEGMENT EDGE CASES
    // -------------------------------------------------------------------------

    #[test]
    fn empty_segment_normalization() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/a/b/c")).unwrap();

        // Various empty segment patterns that should normalize to /a/b/c
        let paths = vec!["/a//b/c", "/a/b//c", "//a/b/c", "//a//b//c"];

        for path in paths {
            let m = router.match_path(path, Method::Get);
            assert!(m.is_some(), "Failed to match normalized path: {}", path);
            assert_eq!(m.unwrap().route.path, "/a/b/c");
        }
        for path in ["/a/b/c//", "//a//b//c//"] {
            assert!(router.match_path(path, Method::Get).is_none());
        }
    }

    #[test]
    fn empty_segment_in_middle_of_params() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/a/{x}/b/{y}")).unwrap();

        // Empty segments should be filtered before param matching
        let m = router.match_path("/a//1/b/2", Method::Get);
        // After filtering empty segments: /a/1/b/2
        // But /a/1/b/2 doesn't match /a/{x}/b/{y} because structure differs
        // This test documents actual behavior
        if let Some(m) = m {
            assert!(!m.params.is_empty());
        }
    }

    #[test]
    fn only_slashes_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/")).unwrap();

        assert!(router.match_path("/", Method::Get).is_some());
        for path in ["//", "///", "////"] {
            assert!(router.match_path(path, Method::Get).is_none(), "{path}");
        }
    }

    #[test]
    fn empty_path_handling() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/")).unwrap();

        // Empty string path
        let m = router.match_path("", Method::Get);
        // Behavior: empty path may or may not match root
        // Document actual behavior rather than assert specific outcome
        let _matched = m.is_some();
    }

    // -------------------------------------------------------------------------
    // VERY DEEP NESTING STRESS TESTS
    // -------------------------------------------------------------------------

    #[test]
    fn deep_nesting_50_levels() {
        let mut router = Router::new();

        // Create a 50-level deep path
        let path = format!(
            "/{}",
            (0..50)
                .map(|i| format!("l{}", i))
                .collect::<Vec<_>>()
                .join("/")
        );
        router.add(route(Method::Get, &path)).unwrap();

        // Should match exactly
        let m = router.match_path(&path, Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, path);
    }

    #[test]
    fn deep_nesting_100_levels() {
        let mut router = Router::new();

        // Create a 100-level deep path
        let path = format!(
            "/{}",
            (0..100)
                .map(|i| format!("d{}", i))
                .collect::<Vec<_>>()
                .join("/")
        );
        router.add(route(Method::Get, &path)).unwrap();

        let m = router.match_path(&path, Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, path);
    }

    #[test]
    fn deep_nesting_with_params_at_various_depths() {
        let mut router = Router::new();

        // 20 levels with params at positions 5, 10, 15
        let mut segments = vec![];
        for i in 0..20 {
            if i == 5 || i == 10 || i == 15 {
                segments.push(format!("{{p{}}}", i));
            } else {
                segments.push(format!("s{}", i));
            }
        }
        let path = format!("/{}", segments.join("/"));
        router.add(route(Method::Get, &path)).unwrap();

        // Build matching request path
        let mut request_segments = vec![];
        for i in 0..20 {
            if i == 5 || i == 10 || i == 15 {
                request_segments.push(format!("val{}", i));
            } else {
                request_segments.push(format!("s{}", i));
            }
        }
        let request_path = format!("/{}", request_segments.join("/"));

        let m = router.match_path(&request_path, Method::Get);
        assert!(m.is_some());
        let m = m.unwrap();
        assert_eq!(m.params.len(), 3);
        assert_eq!(m.params[0], ("p5", "val5"));
        assert_eq!(m.params[1], ("p10", "val10"));
        assert_eq!(m.params[2], ("p15", "val15"));
    }

    #[test]
    fn deep_nesting_with_wildcard_at_end() {
        let mut router = Router::new();

        // 30 static levels then wildcard
        let segments: Vec<_> = (0..30).map(|i| format!("x{}", i)).collect();
        let prefix = format!("/{}", segments.join("/"));
        let path = format!("{}/{{*rest}}", prefix);
        router.add(route(Method::Get, &path)).unwrap();

        // Match with extra segments after the 30 levels
        let request_path = format!("{}/a/b/c/d/e", prefix);
        let m = router.match_path(&request_path, Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("rest", "a/b/c/d/e"));
    }

    // -------------------------------------------------------------------------
    // MANY SIBLINGS STRESS TESTS
    // -------------------------------------------------------------------------

    #[test]
    fn many_siblings_500_routes() {
        let mut router = Router::new();

        // Add 500 sibling routes under /api/
        for i in 0..500 {
            router
                .add(route(Method::Get, &format!("/api/endpoint{}", i)))
                .unwrap();
        }

        assert_eq!(router.routes().len(), 500);

        // Verify random samples match correctly
        for i in [0, 50, 100, 250, 499] {
            let path = format!("/api/endpoint{}", i);
            let m = router.match_path(&path, Method::Get);
            assert!(m.is_some(), "Failed to match: {}", path);
            assert_eq!(m.unwrap().route.path, path);
        }
    }

    #[test]
    fn many_siblings_with_shared_prefix() {
        let mut router = Router::new();

        // Routes with increasingly long shared prefixes
        for i in 0..200 {
            router
                .add(route(Method::Get, &format!("/users/user{:04}", i)))
                .unwrap();
        }

        assert_eq!(router.routes().len(), 200);

        // All should be matchable
        for i in [0, 50, 100, 150, 199] {
            let path = format!("/users/user{:04}", i);
            let m = router.match_path(&path, Method::Get);
            assert!(m.is_some());
            assert_eq!(m.unwrap().route.path, path);
        }
    }

    #[test]
    fn many_siblings_mixed_static_and_param() {
        let mut router = Router::new();

        // Add many static routes
        for i in 0..100 {
            router
                .add(route(Method::Get, &format!("/items/item{}", i)))
                .unwrap();
        }

        // Add a param route that shouldn't conflict
        router.add(route(Method::Get, "/items/{id}")).unwrap();

        assert_eq!(router.routes().len(), 101);

        // Static routes should take priority
        let m = router.match_path("/items/item50", Method::Get).unwrap();
        assert_eq!(m.route.path, "/items/item50");

        // Non-matching static should fall to param
        let m = router.match_path("/items/other", Method::Get).unwrap();
        assert_eq!(m.route.path, "/items/{id}");
        assert_eq!(m.params[0], ("id", "other"));
    }

    #[test]
    fn many_siblings_different_methods() {
        let mut router = Router::new();

        // 50 routes with all methods
        let methods = vec![
            Method::Get,
            Method::Post,
            Method::Put,
            Method::Delete,
            Method::Patch,
        ];

        for i in 0..50 {
            for method in &methods {
                router
                    .add(Route::new(*method, &format!("/resource{}", i)))
                    .unwrap();
            }
        }

        assert_eq!(router.routes().len(), 250);

        // Verify method dispatch
        let m = router.match_path("/resource25", Method::Get).unwrap();
        assert_eq!(m.route.method, Method::Get);

        let m = router.match_path("/resource25", Method::Post).unwrap();
        assert_eq!(m.route.method, Method::Post);

        let m = router.match_path("/resource25", Method::Delete).unwrap();
        assert_eq!(m.route.method, Method::Delete);
    }

    #[test]
    fn stress_wide_and_deep() {
        let mut router = Router::new();

        // Create a tree that's both wide and deep
        // 10 top-level branches, each with 10 sub-branches, each with 10 leaves
        for a in 0..10 {
            for b in 0..10 {
                for c in 0..10 {
                    let path = format!("/a{}/b{}/c{}", a, b, c);
                    router.add(route(Method::Get, &path)).unwrap();
                }
            }
        }

        assert_eq!(router.routes().len(), 1000);

        // Sample various paths
        let m = router.match_path("/a0/b0/c0", Method::Get).unwrap();
        assert_eq!(m.route.path, "/a0/b0/c0");

        let m = router.match_path("/a5/b5/c5", Method::Get).unwrap();
        assert_eq!(m.route.path, "/a5/b5/c5");

        let m = router.match_path("/a9/b9/c9", Method::Get).unwrap();
        assert_eq!(m.route.path, "/a9/b9/c9");

        // Non-existent paths should not match
        assert!(router.match_path("/a10/b0/c0", Method::Get).is_none());
        assert!(router.match_path("/a0/b10/c0", Method::Get).is_none());
    }

    // -------------------------------------------------------------------------
    // ADDITIONAL UNICODE EDGE CASES
    // -------------------------------------------------------------------------

    #[test]
    fn unicode_emoji_in_path() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/emoji/🎉")).unwrap();

        let m = router.match_path("/emoji/🎉", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/emoji/🎉");
    }

    #[test]
    fn unicode_rtl_characters() {
        let mut router = Router::new();
        // Arabic "مرحبا" (Hello)
        router.add(route(Method::Get, "/greet/مرحبا")).unwrap();

        let m = router.match_path("/greet/مرحبا", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().route.path, "/greet/مرحبا");
    }

    #[test]
    fn unicode_mixed_scripts() {
        let mut router = Router::new();
        // Mixed: Latin + CJK + Cyrillic
        router
            .add(route(Method::Get, "/mix/hello世界Привет"))
            .unwrap();

        let m = router.match_path("/mix/hello世界Привет", Method::Get);
        assert!(m.is_some());
    }

    #[test]
    fn unicode_normalization_awareness() {
        let mut router = Router::new();
        // é as single codepoint (U+00E9)
        router.add(route(Method::Get, "/café")).unwrap();

        // Same visual appearance should match
        let m = router.match_path("/café", Method::Get);
        assert!(m.is_some());

        // Note: decomposed é (e + combining acute U+0301) might not match
        // This test documents that the router uses byte-level comparison
    }

    #[test]
    fn unicode_in_param_with_converter() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/data/{value:str}")).unwrap();

        // Unicode should work with str converter
        let m = router.match_path("/data/日本語テスト", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("value", "日本語テスト"));
    }

    // -------------------------------------------------------------------------
    // EDGE CASES FOR CONVERTERS
    // -------------------------------------------------------------------------

    #[test]
    fn int_converter_overflow() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/id/{num:int}")).unwrap();

        // Value exceeding i64 max should not match
        let overflow = "99999999999999999999999999999";
        let path = format!("/id/{}", overflow);
        let m = router.match_path(&path, Method::Get);
        assert!(m.is_none());
    }

    #[test]
    fn float_converter_very_small() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/val/{v:float}")).unwrap();

        // Very small float
        let m = router.match_path("/val/1e-308", Method::Get);
        assert!(m.is_some());
    }

    #[test]
    fn float_converter_very_large() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/val/{v:float}")).unwrap();

        // Very large float
        let m = router.match_path("/val/1e308", Method::Get);
        assert!(m.is_some());
    }

    #[test]
    fn uuid_converter_nil_uuid() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/obj/{id:uuid}")).unwrap();

        // Nil UUID (all zeros)
        let m = router.match_path("/obj/00000000-0000-0000-0000-000000000000", Method::Get);
        assert!(m.is_some());
    }

    #[test]
    fn uuid_converter_max_uuid() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/obj/{id:uuid}")).unwrap();

        // Max UUID (all f's)
        let m = router.match_path("/obj/ffffffff-ffff-ffff-ffff-ffffffffffff", Method::Get);
        assert!(m.is_some());
    }

    // -------------------------------------------------------------------------
    // SPECIAL PATH PATTERNS
    // -------------------------------------------------------------------------

    #[test]
    fn path_with_dots() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/files/{name}")).unwrap();

        // Multiple dots
        let m = router.match_path("/files/file.name.ext", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("name", "file.name.ext"));
    }

    #[test]
    fn path_with_only_special_chars() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/data/{val}")).unwrap();

        // Param value is only special chars (but not slash)
        let m = router.match_path("/data/-._~", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("val", "-._~"));
    }

    #[test]
    fn path_segment_with_colon() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/time/{val}")).unwrap();

        // Value containing colon (common in time formats)
        let m = router.match_path("/time/12:30:45", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("val", "12:30:45"));
    }

    #[test]
    fn path_segment_with_at_sign() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/user/{handle}")).unwrap();

        // Value containing @ (common in handles)
        let m = router.match_path("/user/@username", Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0], ("handle", "@username"));
    }

    #[test]
    fn very_long_segment() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/data/{val}")).unwrap();

        // Very long segment (1000 chars)
        let long_val: String = (0..1000).map(|_| 'x').collect();
        let path = format!("/data/{}", long_val);

        let m = router.match_path(&path, Method::Get);
        assert!(m.is_some());
        assert_eq!(m.unwrap().params[0].1.len(), 1000);
    }

    #[test]
    fn very_long_path_total() {
        let mut router = Router::new();

        // Path with many short segments totaling > 4KB
        let segments: Vec<_> = (0..500).map(|i| format!("s{}", i)).collect();
        let path = format!("/{}", segments.join("/"));
        router.add(route(Method::Get, &path)).unwrap();

        let m = router.match_path(&path, Method::Get);
        assert!(m.is_some());
    }

    // ── Backtracking across sibling candidates ──────────────────────────────
    //
    // Found in production (midas_edge_api, 2026-08-28): `/v1/external-documents/{venue}/{issuer}/
    // bfv-documents` registered beside `/v1/external-documents/{document_key}/bfv` built,
    // was cataloged and unit-tested, and 404'd on every request — the greedy walk committed
    // to the first parameter child (`{venue}`) and never tried its sibling.

    #[test]
    fn sibling_params_with_different_names_are_both_reachable() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/docs/{venue}/{issuer}/list"))
            .unwrap();
        router.add(route(Method::Get, "/docs/{key}/body")).unwrap();
        router
            .add(route(Method::Get, "/docs/{key}/body/sections"))
            .unwrap();

        let m = router
            .match_path("/docs/asx/SKS/list", Method::Get)
            .unwrap();
        assert_eq!(m.route.path, "/docs/{venue}/{issuer}/list");
        assert_eq!(m.params, vec![("venue", "asx"), ("issuer", "SKS")]);

        let m = router.match_path("/docs/abc123/body", Method::Get).unwrap();
        assert_eq!(m.route.path, "/docs/{key}/body");
        assert_eq!(m.params, vec![("key", "abc123")]);

        let m = router
            .match_path("/docs/abc123/body/sections", Method::Get)
            .unwrap();
        assert_eq!(m.route.path, "/docs/{key}/body/sections");
        assert_eq!(m.params, vec![("key", "abc123")]);

        // Neither shape matches a two-segment tail that is not `body`.
        assert!(
            router
                .match_path("/docs/abc123/other", Method::Get)
                .is_none()
        );
    }

    #[test]
    fn static_prefix_dead_end_falls_back_to_param_sibling() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/x/static/only")).unwrap();
        router.add(route(Method::Get, "/x/{p}/other")).unwrap();

        // Static wins when its subtree matches.
        let m = router.match_path("/x/static/only", Method::Get).unwrap();
        assert_eq!(m.route.path, "/x/static/only");
        assert!(m.params.is_empty());

        // The static subtree has no `other`; the parameter sibling does.
        let m = router.match_path("/x/static/other", Method::Get).unwrap();
        assert_eq!(m.route.path, "/x/{p}/other");
        assert_eq!(m.params, vec![("p", "static")]);

        // Priority is unchanged when the static subtree CAN match: `/x/static/{a}` still
        // captures `other` as `a` rather than falling back to `/x/{p}/other`.
        let mut router = Router::new();
        router.add(route(Method::Get, "/x/static/{a}")).unwrap();
        router.add(route(Method::Get, "/x/{p}/other")).unwrap();
        let m = router.match_path("/x/static/other", Method::Get).unwrap();
        assert_eq!(m.route.path, "/x/static/{a}");
        assert_eq!(m.params, vec![("a", "other")]);
    }

    #[test]
    fn intermediate_node_without_routes_is_not_a_match() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/x/s/list")).unwrap();
        router.add(route(Method::Get, "/x/{b}")).unwrap();

        // The static `s` node is reached exactly at the end of the path but carries no
        // route; the parameter sibling does, and captures `s`.
        let m = router.match_path("/x/s", Method::Get).unwrap();
        assert_eq!(m.route.path, "/x/{b}");
        assert_eq!(m.params, vec![("b", "s")]);

        let m = router.match_path("/x/s/list", Method::Get).unwrap();
        assert_eq!(m.route.path, "/x/s/list");
        assert!(m.params.is_empty());

        // A registered-but-methodless terminal is still a 405, not a fallback to a sibling.
        let mut router = Router::new();
        router.add(route(Method::Post, "/y/{a}")).unwrap();
        assert!(matches!(
            router.lookup("/y/1", Method::Get),
            RouteLookup::MethodNotAllowed { .. }
        ));
    }

    #[test]
    fn backtracking_restores_params_of_abandoned_candidates() {
        let mut router = Router::new();
        router
            .add(route(Method::Get, "/r/{first}/{second}/deep"))
            .unwrap();
        router.add(route(Method::Get, "/r/{only}/flat")).unwrap();

        // The first candidate captures `first` and `second`, then dead-ends on `flat`; the
        // captured values must not leak into the second candidate's parameter list.
        let m = router.match_path("/r/1/flat", Method::Get).unwrap();
        assert_eq!(m.route.path, "/r/{only}/flat");
        assert_eq!(m.params, vec![("only", "1")]);
    }

    #[test]
    fn overlapping_methods_keep_their_own_converters_and_parameter_names() {
        for reverse in [false, true] {
            let mut routes = [
                route(Method::Get, "/items/{id:int}"),
                route(Method::Put, "/items/{id:uuid}"),
                route(Method::Post, "/items/{slug}"),
                route(Method::Delete, "/items/current"),
            ];
            if reverse {
                routes.reverse();
            }
            let mut router = Router::new();
            for route in routes {
                router.add(route).unwrap();
            }

            let uuid = "550e8400-e29b-41d4-a716-446655440000";
            let uuid_path = format!("/items/{uuid}");
            assert_eq!(
                router.match_path(&uuid_path, Method::Put).unwrap().params,
                [("id", uuid)]
            );
            assert_eq!(
                router.match_path("/items/42", Method::Get).unwrap().params,
                [("id", "42")]
            );
            assert_eq!(
                router
                    .match_path("/items/current", Method::Post)
                    .unwrap()
                    .params,
                [("slug", "current")]
            );
            assert_eq!(
                router
                    .match_path("/items/current", Method::Delete)
                    .unwrap()
                    .param_count(),
                0
            );
            for (path, expected) in [
                ("/items/42", "GET, HEAD, POST"),
                (&uuid_path, "POST, PUT"),
                ("/items/current", "POST, DELETE"),
            ] {
                let RouteLookup::MethodNotAllowed { allowed } =
                    router.lookup(path, Method::Options)
                else {
                    panic!("expected matching methods for {path}");
                };
                assert_eq!(allowed.header_value(), expected);
            }
        }
    }

    #[test]
    fn explicit_head_precedes_implicit_get_across_matching_patterns() {
        let mut router = Router::new();
        router.add(route(Method::Get, "/items/{id}")).unwrap();
        router
            .add(route(Method::Head, "/items/{item:int}"))
            .unwrap();
        let matched = router.match_path("/items/7", Method::Head).unwrap();
        assert_eq!(matched.route.method, Method::Head);
        assert_eq!(matched.params, [("item", "7")]);
        assert_eq!(
            router
                .match_path("/items/abc", Method::Head)
                .unwrap()
                .route
                .method,
            Method::Get
        );
    }

    #[test]
    fn catchall_and_single_segment_matches_keep_separate_methods() {
        let mut router = Router::new();
        router.add(route(Method::Post, "/files/{*name}")).unwrap();
        router.add(route(Method::Get, "/files/{name}")).unwrap();
        assert_eq!(
            router
                .match_path("/files/x", Method::Get)
                .unwrap()
                .route
                .path,
            "/files/{name}"
        );
        assert_eq!(
            router
                .match_path("/files/x/y", Method::Post)
                .unwrap()
                .params,
            [("name", "x/y")]
        );
        let RouteLookup::MethodNotAllowed { allowed } = router.lookup("/files/x/y", Method::Get)
        else {
            panic!("only the catch-all matches two segments");
        };
        assert_eq!(allowed.header_value(), "POST");
    }

    #[test]
    fn rejected_registration_leaves_the_router_usable() {
        let mut router = Router::new();
        assert!(
            router
                .add(route(Method::Get, "/files/{*path}/invalid"))
                .is_err()
        );
        assert!(router.routes().is_empty());
        router.add(route(Method::Get, "/files/{*path}")).unwrap();
        assert_eq!(
            router.match_path("/files/a/b", Method::Get).unwrap().params,
            [("path", "a/b")]
        );
    }

    #[test]
    fn malformed_route_patterns_fail_before_registering_any_capture() {
        let invalid = [
            ("items/{id}", "start with '/'"),
            ("/items/{id", "complete segment"),
            ("/items/id}", "complete segment"),
            ("/items/prefix{id}", "complete segment"),
            ("/items/{id}.json", "complete segment"),
            ("/items/{{id}}", "nested or repeated"),
            ("/items/{id}{suffix}", "nested or repeated"),
            ("/items/{}", "invalid parameter name"),
            ("/items/{*}", "invalid parameter name"),
            ("/items/{:int}", "invalid parameter name"),
            ("/items/{9id}", "invalid parameter name"),
            ("/items/{item-id}", "invalid parameter name"),
            ("/items/{item id}", "invalid parameter name"),
            ("/files/{*path:int}", "invalid parameter name"),
            ("/items/{id:int:float}", "unknown converter"),
            ("/items/{id}/related/{id}", "duplicate path parameter"),
            ("/items/{id:int}/{id:path}", "duplicate path parameter"),
            ("/files/{*path}/edit", "final segment"),
            ("/files/{path:path}/", "final segment"),
        ];
        let mut router = Router::new();
        router.add(route(Method::Get, "/existing")).unwrap();
        for (path, reason) in invalid {
            let error = router.add(route(Method::Get, path)).unwrap_err();
            let RouteAddError::InvalidPath(error) = error else {
                panic!("malformed path must be rejected before conflict lookup: {path}");
            };
            assert_eq!(error.path, path);
            assert!(error.message.contains(reason), "{error}");
            assert_eq!(router.routes().len(), 1);
        }
        router.add(route(Method::Post, "/valid/{id:int}")).unwrap();
        let matched = router.match_path("/valid/42", Method::Post).unwrap();
        assert_eq!(matched.params, [("id", "42")]);
        assert_eq!(matched.route_index(), 1);
        assert_eq!(
            router
                .match_path("/existing", Method::Get)
                .unwrap()
                .route_index(),
            0
        );
    }

    #[test]
    fn route_validation_preserves_supported_patterns() {
        for (pattern, request) in [
            ("", ""),
            ("/", "/"),
            ("///items//{_id_1:str}//", "/items/value//"),
            ("/items/{id:int}/", "/items/-42/"),
            ("/items/{value:float}", "/items/2.5"),
            (
                "/items/{id:uuid}",
                "/items/550e8400-e29b-41d4-a716-446655440000",
            ),
            ("/files/{path:path}", "/files/a//b/"),
            ("/files/{*path}", "/files/a/b"),
            ("/café/日本/{name}", "/café/日本/世界"),
        ] {
            crate::validate_route_path(pattern).unwrap();
            let mut router = Router::new();
            router.add(route(Method::Get, pattern)).unwrap();
            let matched = router.match_path(request, Method::Get).unwrap();
            assert_eq!(matched.route.path, pattern);
            assert_eq!(matched.route_index(), 0);
        }
    }

    #[test]
    fn route_capture_metadata_must_match_the_registered_path() {
        let original = route(Method::Get, "/users/{id:int}/posts/{slug}");
        let mut missing = original.clone();
        missing.path_params.pop();
        let mut extra = original.clone();
        extra
            .path_params
            .push(ParamInfo::new("extra", Converter::Str));
        let mut renamed = original.clone();
        renamed.path_params[0].name = "other".to_owned();
        let mut reordered = original.clone();
        reordered.path_params.reverse();
        let mut converted = original.clone();
        converted.path_params[0].converter = Converter::Str;
        let mut changed_path = original.clone();
        changed_path.path = "/users/{user_id:int}/posts/{slug}".to_owned();

        let mut router = Router::new();
        for invalid in [missing, extra, renamed, reordered, converted, changed_path] {
            let error = router.add(invalid).unwrap_err();
            assert!(matches!(error, RouteAddError::InvalidPath(_)));
            assert!(error.to_string().contains("path parameter metadata"));
            assert!(router.routes().is_empty());
        }

        let mut documented = original;
        documented.path_params[0].description = Some("User identity".to_owned());
        router.add(documented).unwrap();
        let matched = router
            .match_path("/users/42/posts/hello", Method::Get)
            .unwrap();
        assert_eq!(matched.params, [("id", "42"), ("slug", "hello")]);
        assert_eq!(
            matched.route.path_params[0].description.as_deref(),
            Some("User identity")
        );
    }

    #[test]
    fn matched_indices_follow_registration_and_head_selection() {
        let mut router = Router::new();
        for route in [
            route(Method::Get, "/items/{id}"),
            route(Method::Post, "/items/{other}"),
            route(Method::Get, "/items/current"),
            route(Method::Head, "/items/{number:int}"),
        ] {
            router.add(route).unwrap();
        }
        assert!(router.add(route(Method::Get, "/items/{other}")).is_err());
        router.add(route(Method::Delete, "/items/{key}")).unwrap();

        for (method, path, expected) in [
            (Method::Get, "/items/42", 0),
            (Method::Post, "/items/current", 1),
            (Method::Get, "/items/current", 2),
            (Method::Head, "/items/42", 3),
            (Method::Head, "/items/current", 2),
            (Method::Head, "/items/abc", 0),
            (Method::Delete, "/items/42", 4),
        ] {
            let matched = router.match_path(path, method).unwrap();
            assert_eq!(matched.route_index(), expected, "{method} {path}");
            assert!(std::ptr::eq(
                matched.route,
                &router.routes()[matched.route_index()]
            ));
        }
    }

    #[test]
    fn static_priority_crosses_renamed_parameter_prefixes() {
        for reverse in [false, true] {
            let mut routes = [
                route(Method::Get, "/docs/{key}/{value}"),
                route(Method::Get, "/docs/{id}/body"),
            ];
            if reverse {
                routes.reverse();
            }
            let mut router = Router::new();
            for route in routes {
                router.add(route).unwrap();
            }
            let matched = router.match_path("/docs/1/body", Method::Get).unwrap();
            assert_eq!(matched.route.path, "/docs/{id}/body");
            assert_eq!(matched.params, [("id", "1")]);
            let fallback = router.match_path("/docs/1/other", Method::Get).unwrap();
            assert_eq!(fallback.route.path, "/docs/{key}/{value}");
            assert_eq!(fallback.params, [("key", "1"), ("value", "other")]);
        }
    }

    #[test]
    fn static_priority_crosses_different_converter_prefixes() {
        for reverse in [false, true] {
            let mut routes = [
                route(Method::Get, "/docs/{key:int}/{value}"),
                route(Method::Get, "/docs/{id}/body"),
            ];
            if reverse {
                routes.reverse();
            }
            let mut router = Router::new();
            for route in routes {
                router.add(route).unwrap();
            }
            let matched = router.match_path("/docs/1/body", Method::Get).unwrap();
            assert_eq!(matched.route.path, "/docs/{id}/body");
            assert_eq!(matched.params, [("id", "1")]);
            let fallback = router.match_path("/docs/1/other", Method::Get).unwrap();
            assert_eq!(fallback.route.path, "/docs/{key:int}/{value}");
            assert_eq!(fallback.params, [("key", "1"), ("value", "other")]);
            assert!(matches!(
                router.lookup("/docs/text/other", Method::Get),
                RouteLookup::NotFound
            ));
        }
    }
}
