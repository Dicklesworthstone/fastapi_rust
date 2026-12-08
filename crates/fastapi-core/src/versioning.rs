//! Enforced API version selection for routes and mounted applications.
//!
//! Supports three strategies for API version negotiation:
//!
//! - **URL prefix**: `/v1/users`, `/v2/users`
//! - **Header**: `X-API-Version: 1`
//! - **Accept header**: `application/vnd.myapi.v1+json`
//!
//! # Example
//!
//! ```
//! use fastapi_core::versioning::{ApiVersion, VersionStrategy, VersionConfig, VersionMiddleware};
//!
//! let config = VersionConfig::new()
//!     .strategy(VersionStrategy::UrlPrefix)
//!     .current(2)
//!     .supported(&[1, 2])
//!     .deprecated(&[1]);
//!
//! let v = ApiVersion::from_path("/v1/users");
//! assert_eq!(v, Some(ApiVersion(1)));
//! assert!(config.is_deprecated(&ApiVersion(1)));
//! let middleware = VersionMiddleware::new(config).unwrap();
//! ```
//!
//! Install [`VersionMiddleware`] on the application and accept [`ApiVersion`] in
//! typed handlers. Missing selectors use the configured current version;
//! malformed selectors return 400 and unsupported versions return 406. URL
//! selection checks the application's current routing path without rewriting it.
//! Register versioned paths explicitly, or install the middleware on a mounted
//! application whose path starts with `/v1`, `/v2`, and so on.
//!
//! Header-based policies add `Vary` even for defaults and rejections. Successful
//! selection adds `X-API-Version`; deprecated versions add the custom
//! `X-API-Deprecation` warning. Accept selection also labels conventional JSON
//! responses with the selected vendor media type. It does not convert non-JSON
//! responses or generate OpenAPI parameters for a runtime policy.

use crate::app::resolve_exception_or_into_response;
use crate::extract::FromRequest;
use crate::middleware::{BoxFuture, ControlFlow, Middleware};
use crate::{HttpError, IntoResponse, Request, RequestContext, Response, StatusCode};
use std::fmt;
use std::sync::Arc;

/// An API version number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ApiVersion(pub u32);

impl ApiVersion {
    /// Extract version from a URL path prefix like `/v1/...`.
    ///
    /// Returns `None` if the path doesn't start with `/v<N>`.
    pub fn from_path(path: &str) -> Option<Self> {
        let path = path.strip_prefix('/')?;
        let seg = path.split('/').next()?;
        let ver_str = seg.strip_prefix('v').or_else(|| seg.strip_prefix('V'))?;
        parse_version(ver_str)
    }

    /// Extract version from a header value like `"2"` or `"v2"`.
    pub fn from_header_value(value: &str) -> Option<Self> {
        let trimmed = trim_ows(value);
        let num_str = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        parse_version(num_str)
    }

    /// Extract version from an Accept header like `application/vnd.myapi.v2+json`.
    ///
    /// Chooses the highest-quality concrete vendor JSON version. Invalid
    /// syntax, zero-quality ranges, and version-like parameter values do not
    /// produce a version. Application policy uses its configured vendor family
    /// and supported set instead; this standalone helper has neither.
    pub fn from_accept_header(accept: &str) -> Option<Self> {
        let ranges = parse_accept(accept).ok()?;
        let mut selected = None;
        for range in &ranges {
            let media = range.media.to_ascii_lowercase();
            let Some((family, _)) = media.rsplit_once(".v") else {
                continue;
            };
            if !family.starts_with("application/vnd.") {
                continue;
            }
            let Some(version) = family_version(&media, family).ok().flatten() else {
                continue;
            };
            let quality = exact_quality(&ranges, &media).unwrap_or(0);
            if quality > 0 && selected.is_none_or(|(_, previous)| quality > previous) {
                selected = Some((version, quality));
            }
        }
        selected.map(|(version, _)| version)
    }

    /// Strip the version prefix from a path.
    ///
    /// `/v1/users` → `/users`, `/v2/items/5` → `/items/5`.
    /// Returns the original path if no version prefix is found.
    pub fn strip_prefix(path: &str) -> &str {
        if Self::from_path(path).is_none() {
            return path;
        }
        path[1..].find('/').map_or("/", |index| &path[index + 1..])
    }
}

impl fmt::Display for ApiVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// Strategy for extracting the API version from a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionStrategy {
    /// Version in URL path prefix: `/v1/users`.
    UrlPrefix,
    /// Version in a custom header (default: `X-API-Version`).
    Header,
    /// Version in Accept header: `application/vnd.myapi.v1+json`.
    AcceptHeader,
}

/// Configuration for API versioning.
#[derive(Debug, Clone)]
pub struct VersionConfig {
    /// How to extract the version.
    pub strategy: VersionStrategy,
    /// The current (latest) version.
    pub current_version: u32,
    /// All supported versions.
    pub supported_versions: Vec<u32>,
    /// Deprecated versions (still work, but emit a warning header).
    pub deprecated_versions: Vec<u32>,
    /// Header name for the Header strategy.
    pub version_header: String,
    /// Vendor JSON media type prefix, without `.v<N>+json`.
    pub accept_media_type_prefix: String,
}

impl Default for VersionConfig {
    fn default() -> Self {
        Self {
            strategy: VersionStrategy::UrlPrefix,
            current_version: 1,
            supported_versions: vec![1],
            deprecated_versions: Vec::new(),
            version_header: "X-API-Version".to_string(),
            accept_media_type_prefix: "application/vnd.api".to_string(),
        }
    }
}

impl VersionConfig {
    /// Create a new version config with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the versioning strategy.
    #[must_use]
    pub fn strategy(mut self, strategy: VersionStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Set the current version.
    #[must_use]
    pub fn current(mut self, version: u32) -> Self {
        self.current_version = version;
        self
    }

    /// Set supported versions.
    #[must_use]
    pub fn supported(mut self, versions: &[u32]) -> Self {
        self.supported_versions = versions.to_vec();
        self
    }

    /// Set deprecated versions.
    #[must_use]
    pub fn deprecated(mut self, versions: &[u32]) -> Self {
        self.deprecated_versions = versions.to_vec();
        self
    }

    /// Set the version header name.
    #[must_use]
    pub fn version_header(mut self, name: impl Into<String>) -> Self {
        self.version_header = name.into();
        self
    }

    /// Set the vendor JSON family used by the Accept strategy.
    ///
    /// For example, `application/vnd.inventory` selects media types such as
    /// `application/vnd.inventory.v2+json`.
    #[must_use]
    pub fn accept_media_type_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.accept_media_type_prefix = prefix.into();
        self
    }

    /// Validate the policy before installing it on an application.
    pub fn validate(&self) -> Result<(), VersionConfigError> {
        if !self.supported_versions.contains(&self.current_version) {
            return Err(VersionConfigError::CurrentVersionNotSupported);
        }
        if self
            .deprecated_versions
            .iter()
            .any(|version| !self.supported_versions.contains(version))
        {
            return Err(VersionConfigError::DeprecatedVersionNotSupported);
        }
        if !is_token(&self.version_header) || self.version_header == "*" {
            return Err(VersionConfigError::InvalidHeaderName);
        }
        let prefix = self.accept_media_type_prefix.to_ascii_lowercase();
        let Some(vendor) = prefix.strip_prefix("application/vnd.") else {
            return Err(VersionConfigError::InvalidMediaTypePrefix);
        };
        if !is_token(vendor) || vendor.contains(['*', '+']) {
            return Err(VersionConfigError::InvalidMediaTypePrefix);
        }
        Ok(())
    }

    /// Check if a version is supported.
    pub fn is_supported(&self, version: &ApiVersion) -> bool {
        self.supported_versions.contains(&version.0)
    }

    /// Check if a version is deprecated.
    pub fn is_deprecated(&self, version: &ApiVersion) -> bool {
        self.deprecated_versions.contains(&version.0)
    }

    /// Extract version from a request path (URL prefix strategy).
    pub fn extract_from_path(&self, path: &str) -> Option<ApiVersion> {
        ApiVersion::from_path(path)
    }

    /// Extract version from a header value.
    pub fn extract_from_header(&self, value: &str) -> Option<ApiVersion> {
        ApiVersion::from_header_value(value)
    }

    /// Generate deprecation warning header value for a deprecated version.
    pub fn deprecation_warning(&self, version: &ApiVersion) -> Option<String> {
        if self.is_deprecated(version) {
            if version.0 == self.current_version {
                Some(format!("API version {version} is deprecated."))
            } else {
                Some(format!(
                    "API version {} is deprecated. Please migrate to v{}.",
                    version, self.current_version
                ))
            }
        } else {
            None
        }
    }

    fn select(&self, request: &Request) -> Result<ApiVersion, VersionError> {
        let selected = match self.strategy {
            VersionStrategy::UrlPrefix => {
                if let Some(version) = ApiVersion::from_path(request.path()) {
                    version
                } else {
                    let segment = request
                        .path()
                        .strip_prefix('/')
                        .and_then(|path| path.split('/').next());
                    let suffix = segment.and_then(|segment| {
                        segment
                            .strip_prefix('v')
                            .or_else(|| segment.strip_prefix('V'))
                    });
                    if suffix.is_some_and(|suffix| {
                        suffix.is_empty()
                            || suffix.as_bytes()[0].is_ascii_digit()
                            || suffix.starts_with(['+', '-'])
                    }) {
                        return Err(VersionError::MalformedSelector {
                            selector: "URL version prefix",
                        });
                    }
                    ApiVersion(self.current_version)
                }
            }
            VersionStrategy::Header => {
                let mut values = request.headers().get_all(&self.version_header);
                if let Some(value) = values.next() {
                    if values.next().is_some() {
                        return Err(VersionError::MalformedSelector {
                            selector: "API version header",
                        });
                    }
                    std::str::from_utf8(value)
                        .ok()
                        .and_then(ApiVersion::from_header_value)
                        .ok_or(VersionError::MalformedSelector {
                            selector: "API version header",
                        })?
                } else {
                    ApiVersion(self.current_version)
                }
            }
            VersionStrategy::AcceptHeader => return self.select_accept(request),
        };
        if self.is_supported(&selected) {
            Ok(selected)
        } else {
            Err(VersionError::UnsupportedVersion {
                requested: selected,
                supported: self.supported_versions.clone(),
            })
        }
    }

    fn select_accept(&self, request: &Request) -> Result<ApiVersion, VersionError> {
        let mut ranges = Vec::new();
        let mut present = false;
        for value in request.headers().get_all("accept") {
            present = true;
            let value = std::str::from_utf8(value).map_err(|_| malformed_accept())?;
            ranges.extend(parse_accept(value).map_err(|()| malformed_accept())?);
        }
        if !present {
            return Ok(ApiVersion(self.current_version));
        }
        if ranges.is_empty() {
            return Err(malformed_accept());
        }

        // A positive explicit version request must not silently turn into the
        // current version through a wildcard when that version is unsupported.
        // Zero-quality explicit exclusions alone still allow other versions.
        let mut explicit = false;
        for range in &ranges {
            if family_version(range.media, &self.accept_media_type_prefix)
                .map_err(|()| malformed_accept())?
                .is_some()
                && range.quality > 0
            {
                explicit = true;
            }
        }

        let mut selected: Option<(ApiVersion, u16)> = None;
        for &version in &self.supported_versions {
            let media = self.media_type(ApiVersion(version));
            let quality = exact_quality(&ranges, &media).or_else(|| {
                if explicit {
                    None
                } else {
                    wildcard_quality(&ranges)
                }
            });
            let Some(quality) = quality.filter(|quality| *quality > 0) else {
                continue;
            };
            if selected.is_none_or(|(_, previous)| quality > previous)
                || (quality == selected.map_or(0, |(_, previous)| previous)
                    && version == self.current_version)
            {
                selected = Some((ApiVersion(version), quality));
            }
        }
        selected
            .map(|(version, _)| version)
            .ok_or_else(|| VersionError::NotAcceptable {
                supported: self.supported_versions.clone(),
            })
    }

    fn media_type(&self, version: ApiVersion) -> String {
        format!("{}.v{}+json", self.accept_media_type_prefix, version.0)
    }

    fn vary(&self, response: Response) -> Response {
        let name = match self.strategy {
            VersionStrategy::UrlPrefix => return response,
            VersionStrategy::Header => self.version_header.as_str(),
            VersionStrategy::AcceptHeader => "Accept",
        };
        let already_varies = response.headers().iter().any(|(header, value)| {
            header.eq_ignore_ascii_case("vary")
                && value.split(|byte| *byte == b',').any(|field| {
                    let field = field.trim_ascii();
                    field == b"*" || field.eq_ignore_ascii_case(name.as_bytes())
                })
        });
        if already_varies {
            response
        } else {
            response.header("Vary", name.as_bytes().to_vec())
        }
    }
}

/// Invalid version policy detected before an application starts serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionConfigError {
    /// The supported list must include the current version.
    CurrentVersionNotSupported,
    /// Every deprecated version must remain supported.
    DeprecatedVersionNotSupported,
    /// The request header must be a valid HTTP field name other than `*`.
    InvalidHeaderName,
    /// The media prefix must name one `application/vnd.*` family.
    InvalidMediaTypePrefix,
}

impl fmt::Display for VersionConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CurrentVersionNotSupported => "current API version must be supported",
            Self::DeprecatedVersionNotSupported => "deprecated API versions must be supported",
            Self::InvalidHeaderName => "invalid API version header name",
            Self::InvalidMediaTypePrefix => "invalid API version vendor media type prefix",
        })
    }
}

impl std::error::Error for VersionConfigError {}

/// Typed version selection rejection, also available to exception handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionError {
    /// The route requested an API version without installing its policy.
    NotConfigured,
    /// A supplied selector is malformed or ambiguous.
    MalformedSelector {
        /// The source of the malformed input; never contains request values.
        selector: &'static str,
    },
    /// A well-formed URL or header requested an unsupported version.
    UnsupportedVersion {
        /// The requested API version.
        requested: ApiVersion,
        /// Versions accepted by this policy.
        supported: Vec<u32>,
    },
    /// No acceptable supported vendor JSON version remains.
    NotAcceptable {
        /// Versions accepted by this policy.
        supported: Vec<u32>,
    },
}

impl VersionError {
    /// Default HTTP status for this rejection.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::NotConfigured => StatusCode::INTERNAL_SERVER_ERROR,
            Self::MalformedSelector { .. } => StatusCode::BAD_REQUEST,
            Self::UnsupportedVersion { .. } | Self::NotAcceptable { .. } => {
                StatusCode::NOT_ACCEPTABLE
            }
        }
    }
}

impl fmt::Display for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("API version middleware is not configured"),
            Self::MalformedSelector { selector } => write!(f, "Malformed {selector}"),
            Self::UnsupportedVersion { requested, .. } => {
                write!(f, "API version {requested} is not supported")
            }
            Self::NotAcceptable { .. } => f.write_str("No acceptable supported API version"),
        }
    }
}

impl std::error::Error for VersionError {}

impl IntoResponse for VersionError {
    fn into_response(self) -> Response {
        let response = HttpError::new(self.status())
            .with_detail(self.to_string())
            .into_response();
        match self {
            Self::UnsupportedVersion { supported, .. } | Self::NotAcceptable { supported } => {
                response.header(
                    "X-API-Supported-Versions",
                    supported
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                        .into_bytes(),
                )
            }
            _ => response,
        }
    }
}

#[derive(Clone)]
struct SelectedVersion {
    policy: Arc<VersionConfig>,
    version: ApiVersion,
}

impl FromRequest for ApiVersion {
    type Error = VersionError;

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        req.get_extension::<SelectedVersion>()
            .map(|selection| selection.version)
            .ok_or(VersionError::NotConfigured)
    }
}

/// Enforce a validated policy and expose its selection to typed handlers.
///
/// A mounted application's own policy supersedes an outer selection. Each
/// policy still contributes its request header to `Vary`, while the innermost
/// policy owns version and deprecation response metadata. Policy errors use the
/// active application's typed [`VersionError`] exception handler when present.
#[derive(Debug, Clone)]
pub struct VersionMiddleware {
    config: Arc<VersionConfig>,
}

impl VersionMiddleware {
    /// Build immutable middleware, rejecting invalid policies immediately.
    pub fn new(config: VersionConfig) -> Result<Self, VersionConfigError> {
        config.validate()?;
        Ok(Self {
            config: Arc::new(config),
        })
    }

    /// The validated policy used by this middleware.
    #[must_use]
    pub fn config(&self) -> &VersionConfig {
        &self.config
    }
}

impl Middleware for VersionMiddleware {
    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        Box::pin(async move {
            // A rejected nested policy must not retain an outer version as if
            // selection had succeeded for the child application.
            let _ = req.take_extension::<SelectedVersion>();
            match self.config.select(req) {
                Ok(version) => {
                    req.insert_extension(SelectedVersion {
                        policy: Arc::clone(&self.config),
                        version,
                    });
                    ControlFlow::Continue
                }
                Err(error) => {
                    ControlFlow::Break(resolve_exception_or_into_response(ctx, req, error))
                }
            }
        })
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            let mut response = self.config.vary(response);
            if let Some(selection) = req
                .get_extension::<SelectedVersion>()
                .filter(|selection| Arc::ptr_eq(&selection.policy, &self.config))
            {
                response = response
                    .remove_header("X-API-Version")
                    .remove_header("X-API-Deprecation")
                    .header(
                        "X-API-Version",
                        selection.version.0.to_string().into_bytes(),
                    );
                if let Some(warning) = self.config.deprecation_warning(&selection.version) {
                    response = response.header("X-API-Deprecation", warning.into_bytes());
                }
                if self.config.strategy == VersionStrategy::AcceptHeader {
                    let content_type = response.headers().iter().find_map(|(name, value)| {
                        name.eq_ignore_ascii_case("content-type")
                            .then(|| std::str::from_utf8(value).ok())
                            .flatten()
                    });
                    if let Some(content_type) = content_type {
                        let (media, parameters) = content_type
                            .split_once(';')
                            .map_or((content_type, None), |(media, rest)| (media, Some(rest)));
                        if trim_ows(media).eq_ignore_ascii_case("application/json") {
                            let mut selected_type = self.config.media_type(selection.version);
                            if let Some(parameters) = parameters {
                                selected_type.push(';');
                                selected_type.push_str(parameters);
                            }
                            response = response
                                .remove_header("Content-Type")
                                .header("Content-Type", selected_type.into_bytes());
                        }
                    }
                }
            }
            response
        })
    }
}

fn trim_ows(value: &str) -> &str {
    value.trim_matches([' ', '\t'])
}

fn parse_version(value: &str) -> Option<ApiVersion> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().map(ApiVersion)
}

fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

fn malformed_accept() -> VersionError {
    VersionError::MalformedSelector {
        selector: "Accept header",
    }
}

struct AcceptRange<'a> {
    media: &'a str,
    quality: u16,
    parameters_match: bool,
    parameter_specificity: u8,
}

/// Split HTTP lists while respecting quoted strings and escaped quotes.
fn split_quoted(value: &str, delimiter: u8) -> Result<Vec<&str>, ()> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    for (index, byte) in value.bytes().enumerate() {
        if (byte < b' ' && byte != b'\t') || byte == 0x7f {
            return Err(());
        }
        if escaped {
            escaped = false;
        } else if quoted && byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            quoted = !quoted;
        } else if !quoted && byte == delimiter {
            result.push(trim_ows(&value[start..index]));
            start = index + 1;
        }
    }
    if quoted || escaped {
        return Err(());
    }
    result.push(trim_ows(&value[start..]));
    Ok(result)
}

fn parameter_value(value: &str) -> Result<String, ()> {
    if is_token(value) {
        return Ok(value.to_owned());
    }
    let quoted = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .ok_or(())?;
    let mut result = String::new();
    let mut chars = quoted.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => result.push(chars.next().ok_or(())?),
            '"' => return Err(()),
            other => result.push(other),
        }
    }
    Ok(result)
}

fn parse_quality(value: &str) -> Option<u16> {
    let (integer, fraction) = value.split_once('.').unwrap_or((value, ""));
    if !matches!(integer, "0" | "1")
        || fraction.len() > 3
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || (integer == "1" && fraction.bytes().any(|byte| byte != b'0'))
    {
        return None;
    }
    if integer == "1" {
        Some(1000)
    } else {
        let mut quality = 0;
        let mut place = 100;
        for digit in fraction.bytes() {
            quality += u16::from(digit - b'0') * place;
            place /= 10;
        }
        Some(quality)
    }
}

fn parse_accept(value: &str) -> Result<Vec<AcceptRange<'_>>, ()> {
    let mut ranges = Vec::new();
    for item in split_quoted(value, b',')? {
        if item.is_empty() {
            continue;
        }
        let parts = split_quoted(item, b';')?;
        let media = parts[0];
        let (kind, subtype) = media.split_once('/').ok_or(())?;
        if !is_token(kind)
            || !is_token(subtype)
            || (kind == "*" && subtype != "*")
            || (kind != "*" && kind.contains('*'))
            || (subtype != "*" && subtype.contains('*'))
        {
            return Err(());
        }
        let mut quality = None;
        let mut charset = false;
        let mut parameters_match = true;
        for parameter in &parts[1..] {
            let (name, value) = parameter.split_once('=').ok_or(())?;
            let name = trim_ows(name);
            let value = trim_ows(value);
            if !is_token(name) {
                return Err(());
            }
            if name.eq_ignore_ascii_case("q") {
                if quality.is_some() {
                    return Err(());
                }
                quality = Some(parse_quality(value).ok_or(())?);
            } else {
                let value = parameter_value(value)?;
                if name.eq_ignore_ascii_case("charset") {
                    if charset {
                        return Err(());
                    }
                    charset = true;
                    parameters_match &= value.eq_ignore_ascii_case("utf-8");
                } else {
                    parameters_match = false;
                }
            }
        }
        ranges.push(AcceptRange {
            media,
            quality: quality.unwrap_or(1000),
            parameters_match,
            parameter_specificity: u8::from(charset),
        });
    }
    Ok(ranges)
}

fn family_version(media: &str, family: &str) -> Result<Option<ApiVersion>, ()> {
    let Some(prefix) = media.get(..family.len()) else {
        return Ok(None);
    };
    if !prefix.eq_ignore_ascii_case(family) {
        return Ok(None);
    }
    let suffix = &media[family.len()..];
    let Some(version) = suffix
        .strip_prefix(".v")
        .or_else(|| suffix.strip_prefix(".V"))
    else {
        return Ok(None);
    };
    let Some((version, format)) = version.rsplit_once('+') else {
        return Err(());
    };
    if !format.eq_ignore_ascii_case("json") {
        return Ok(None);
    }
    // Media type names are literal: accepting v01 and emitting v1 would return
    // a different concrete media type from the one named by the client.
    if version.len() > 1 && version.starts_with('0') {
        return Err(());
    }
    parse_version(version).map(Some).ok_or(())
}

fn exact_quality(ranges: &[AcceptRange<'_>], media: &str) -> Option<u16> {
    let mut selected: Option<(u8, u16)> = None;
    for range in ranges
        .iter()
        .filter(|range| range.parameters_match && range.media.eq_ignore_ascii_case(media))
    {
        selected = Some(match selected {
            Some((specificity, quality)) if specificity > range.parameter_specificity => {
                (specificity, quality)
            }
            Some((specificity, quality)) if specificity == range.parameter_specificity => {
                (specificity, quality.min(range.quality))
            }
            _ => (range.parameter_specificity, range.quality),
        });
    }
    selected.map(|(_, quality)| quality)
}

fn wildcard_quality(ranges: &[AcceptRange<'_>]) -> Option<u16> {
    exact_quality(ranges, "application/*").or_else(|| exact_quality(ranges, "*/*"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_version_from_path() {
        assert_eq!(ApiVersion::from_path("/v1/users"), Some(ApiVersion(1)));
        assert_eq!(ApiVersion::from_path("/v2/items/5"), Some(ApiVersion(2)));
        assert_eq!(ApiVersion::from_path("/v10/"), Some(ApiVersion(10)));
        assert_eq!(ApiVersion::from_path("/users"), None);
        assert_eq!(ApiVersion::from_path("/"), None);
        assert_eq!(ApiVersion::from_path(""), None);
    }

    #[test]
    fn api_version_from_header() {
        assert_eq!(ApiVersion::from_header_value("1"), Some(ApiVersion(1)));
        assert_eq!(ApiVersion::from_header_value("v2"), Some(ApiVersion(2)));
        assert_eq!(ApiVersion::from_header_value(" 3 "), Some(ApiVersion(3)));
        assert_eq!(ApiVersion::from_header_value("abc"), None);
    }

    #[test]
    fn api_version_from_accept() {
        assert_eq!(
            ApiVersion::from_accept_header("application/vnd.myapi.v1+json"),
            Some(ApiVersion(1))
        );
        assert_eq!(
            ApiVersion::from_accept_header("application/vnd.api.v3+json; charset=utf-8"),
            Some(ApiVersion(3))
        );
        assert_eq!(ApiVersion::from_accept_header("application/json"), None);
    }

    #[test]
    fn strip_version_prefix() {
        assert_eq!(ApiVersion::strip_prefix("/v1/users"), "/users");
        assert_eq!(ApiVersion::strip_prefix("/v2/items/5"), "/items/5");
        assert_eq!(ApiVersion::strip_prefix("/users"), "/users");
        assert_eq!(ApiVersion::strip_prefix("/"), "/");
    }

    #[test]
    fn version_display() {
        assert_eq!(ApiVersion(1).to_string(), "v1");
        assert_eq!(ApiVersion(42).to_string(), "v42");
    }

    #[test]
    fn version_config_builder() {
        let config = VersionConfig::new()
            .strategy(VersionStrategy::Header)
            .current(3)
            .supported(&[1, 2, 3])
            .deprecated(&[1]);

        assert_eq!(config.strategy, VersionStrategy::Header);
        assert_eq!(config.current_version, 3);
        assert!(config.is_supported(&ApiVersion(2)));
        assert!(!config.is_supported(&ApiVersion(4)));
        assert!(config.is_deprecated(&ApiVersion(1)));
        assert!(!config.is_deprecated(&ApiVersion(2)));
    }

    #[test]
    fn deprecation_warning() {
        let config = VersionConfig::new()
            .current(2)
            .supported(&[1, 2])
            .deprecated(&[1]);

        let warning = config.deprecation_warning(&ApiVersion(1));
        assert!(warning.is_some());
        assert!(warning.unwrap().contains("v2"));

        assert!(config.deprecation_warning(&ApiVersion(2)).is_none());
        assert_eq!(
            VersionConfig::new()
                .deprecated(&[1])
                .deprecation_warning(&ApiVersion(1))
                .as_deref(),
            Some("API version v1 is deprecated.")
        );
    }

    #[test]
    fn version_config_defaults() {
        let config = VersionConfig::default();
        assert_eq!(config.strategy, VersionStrategy::UrlPrefix);
        assert_eq!(config.current_version, 1);
        assert_eq!(config.version_header, "X-API-Version");
    }

    #[test]
    fn version_ordering() {
        assert!(ApiVersion(1) < ApiVersion(2));
        assert!(ApiVersion(3) > ApiVersion(1));
        assert_eq!(ApiVersion(1), ApiVersion(1));
    }

    #[test]
    fn numeric_helpers_reject_non_decimal_and_overflow_and_strip_root_consistently() {
        for value in ["", "+1", "-1", "1x", "4294967296", "١", "1\n", "\u{a0}1"] {
            assert_eq!(ApiVersion::from_header_value(value), None, "{value:?}");
        }
        for path in ["/v+1/items", "/v1x/items", "/v4294967296/items", "/v/items"] {
            assert_eq!(ApiVersion::from_path(path), None);
            assert_eq!(ApiVersion::strip_prefix(path), path);
        }
        assert_eq!(ApiVersion::strip_prefix("/v1"), "/");
        assert_eq!(ApiVersion::strip_prefix("/V4294967295/"), "/");
        assert_eq!(
            ApiVersion::from_header_value("V4294967295"),
            Some(ApiVersion(u32::MAX))
        );
    }

    #[test]
    fn standalone_accept_helper_uses_media_ranges_not_parameter_substrings() {
        for value in [
            "application/json; note=\"application/vnd.api.v1+json\"",
            "application/vnd.api.v1junk+json",
            "application/vnd.api.v01+json",
            "application/vnd.api.v1+json;q=0",
            "application/vnd.api.v1+json;q=1, application/vnd.api.v1+json;q=0",
            "application/vnd.api.v1+json;q=NaN",
        ] {
            assert_eq!(ApiVersion::from_accept_header(value), None, "{value}");
        }
        assert_eq!(
            ApiVersion::from_accept_header(
                "text/plain, application/vnd.api.v1+json;q=0.2, application/vnd.api.v2+json;q=0.9"
            ),
            Some(ApiVersion(2))
        );
    }

    #[test]
    fn invalid_policies_fail_before_installation() {
        for (config, expected) in [
            (
                VersionConfig::new().current(2),
                VersionConfigError::CurrentVersionNotSupported,
            ),
            (
                VersionConfig::new().supported(&[]),
                VersionConfigError::CurrentVersionNotSupported,
            ),
            (
                VersionConfig::new().deprecated(&[2]),
                VersionConfigError::DeprecatedVersionNotSupported,
            ),
            (
                VersionConfig::new().version_header("x-version\r\nx-other"),
                VersionConfigError::InvalidHeaderName,
            ),
            (
                VersionConfig::new().version_header("*"),
                VersionConfigError::InvalidHeaderName,
            ),
            (
                VersionConfig::new().accept_media_type_prefix("application/json"),
                VersionConfigError::InvalidMediaTypePrefix,
            ),
            (
                VersionConfig::new().accept_media_type_prefix("application/vnd.*"),
                VersionConfigError::InvalidMediaTypePrefix,
            ),
            (
                VersionConfig::new().accept_media_type_prefix("application/vnd.api+json"),
                VersionConfigError::InvalidMediaTypePrefix,
            ),
        ] {
            assert_eq!(VersionMiddleware::new(config).unwrap_err(), expected);
        }
    }

    #[test]
    fn original_header_occurrences_determine_selection_for_both_transport_views() {
        use crate::Method;

        let header = VersionConfig::new().strategy(VersionStrategy::Header);
        let accept = VersionConfig::new()
            .strategy(VersionStrategy::AcceptHeader)
            .current(2)
            .supported(&[1, 2]);
        for combined in [false, true] {
            let mut request = Request::new(Method::Get, "/");
            request.headers_mut().append("X-API-Version", b"1".to_vec());
            if combined {
                request
                    .headers_mut()
                    .append_with_separator("x-api-version", b"1".to_vec(), b", ");
            } else {
                request.headers_mut().append("x-api-version", b"1".to_vec());
            }
            assert!(matches!(
                header.select(&request),
                Err(VersionError::MalformedSelector { .. })
            ));

            let mut request = Request::new(Method::Get, "/");
            request
                .headers_mut()
                .append("Accept", b"application/vnd.api.v1+json;q=0.9".to_vec());
            if combined {
                request.headers_mut().append_with_separator(
                    "accept",
                    b"application/vnd.api.v2+json;q=0.1".to_vec(),
                    b", ",
                );
            } else {
                request
                    .headers_mut()
                    .append("accept", b"application/vnd.api.v2+json;q=0.1".to_vec());
            }
            assert_eq!(accept.select(&request), Ok(ApiVersion(1)));
        }
        let mut request = Request::new(Method::Get, "/");
        request.headers_mut().insert("x-api-version", vec![0xff]);
        assert!(matches!(
            header.select(&request),
            Err(VersionError::MalformedSelector { .. })
        ));
    }
}
