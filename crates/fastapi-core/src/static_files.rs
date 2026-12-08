//! Static file serving for fastapi_rust.
//!
//! This module provides utilities for serving static files from directories.
//! It includes security measures, caching support, and various configuration options.
//!
//! # Features
//!
//! - Directory mounting at path prefix
//! - Index file support (index.html by default)
//! - Content-Type detection from file extension
//! - Weak metadata ETags and conditional requests without reading file contents
//! - Last-Modified headers
//! - Bounded streaming, HEAD, and single or multipart byte ranges
//! - Optional directory listing
//! - Symlink handling (configurable)
//! - Path traversal prevention
//! - Hidden file exclusion
//!
//! # Example
//!
//! ```
//! use fastapi_core::{App, StaticFiles, StaticFilesConfig};
//!
//! // Basic usage - serve ./public at /static
//! let static_handler = StaticFiles::new("./public")
//!     .prefix("/static");
//! let app = App::builder().static_files(static_handler).build();
//!
//! // Advanced configuration
//! let static_handler = StaticFiles::with_config(StaticFilesConfig {
//!     directory: "./assets".into(),
//!     prefix: "/assets".into(),
//!     index_files: vec!["index.html".into(), "index.htm".into()],
//!     show_hidden: false,
//!     follow_symlinks: false,
//!     enable_etag: true,
//!     enable_last_modified: true,
//!     directory_listing: false,
//!     ..Default::default()
//! });
//! ```
//!
//! # Security
//!
//! This module implements several security measures:
//!
//! - **Path traversal prevention**: Requests containing `.` or `..` components,
//!   repeated slashes, or attempts to escape the root are rejected with 403.
//! - **Hidden file exclusion**: Files starting with `.` are not served by default.
//! - **Symlink protection**: Symlinks are not followed by default to prevent
//!   serving files outside the intended directory.
//!
//! The configured root is trusted. Every requested component, index file, and
//! custom error page is checked against its canonical root. These checks use
//! portable filesystem APIs; they do not provide a race-free sandbox against
//! another process concurrently replacing directories or symlinks. Serve from
//! a directory that untrusted processes cannot modify.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::range::{
    ByteRange, IfRangeResult, MultipartRanges, RangeError, check_if_range, response_ranges,
};
use crate::response::{
    IntoResponse, MultipartFileStream, PreconditionError, RepresentationValidators,
    RequestPreconditions, conditional_response, mime_type_for_extension, open_response_file,
};
use crate::{
    FileStream, Method, Request, RequestContext, Response, ResponseBody, StatusCode, StreamConfig,
};

/// Configuration for static file serving.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StaticFilesConfig {
    /// Root directory to serve files from.
    pub directory: PathBuf,
    /// URL path prefix (e.g., "/static").
    pub prefix: String,
    /// Index files to look for in directories.
    pub index_files: Vec<String>,
    /// Whether to serve hidden files (starting with `.`).
    pub show_hidden: bool,
    /// Whether to follow symlinks.
    pub follow_symlinks: bool,
    /// Whether to generate weak ETags from file size and modification time.
    pub enable_etag: bool,
    /// Whether to add Last-Modified headers.
    pub enable_last_modified: bool,
    /// Whether to enable directory listing.
    pub directory_listing: bool,
    /// Custom 404 page path (relative to directory).
    pub not_found_page: Option<String>,
    /// Additional headers to add to all responses.
    ///
    /// Framing, range, and validator headers are managed by the file server and
    /// cannot be overridden here. Use this for cache policy or security headers.
    /// Malformed or failed preconditions retain `Cache-Control: no-store`;
    /// payload headers are not copied onto a 304 or 412 response.
    pub extra_headers: Vec<(String, String)>,
}

impl Default for StaticFilesConfig {
    fn default() -> Self {
        Self {
            directory: PathBuf::from("."),
            prefix: String::new(),
            index_files: vec!["index.html".to_string()],
            show_hidden: false,
            follow_symlinks: false,
            enable_etag: true,
            enable_last_modified: true,
            directory_listing: false,
            not_found_page: None,
            extra_headers: Vec::new(),
        }
    }
}

impl StaticFilesConfig {
    /// Create a new configuration with the given directory.
    #[must_use]
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            ..Default::default()
        }
    }

    /// Set the URL path prefix.
    #[must_use]
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = normalize_prefix(&prefix.into());
        self
    }

    /// Set the index files to look for.
    #[must_use]
    pub fn index_files(mut self, files: Vec<String>) -> Self {
        self.index_files = files;
        self
    }

    /// Enable or disable showing hidden files.
    #[must_use]
    pub fn show_hidden(mut self, show: bool) -> Self {
        self.show_hidden = show;
        self
    }

    /// Enable or disable following symlinks.
    #[must_use]
    pub fn follow_symlinks(mut self, follow: bool) -> Self {
        self.follow_symlinks = follow;
        self
    }

    /// Enable or disable ETag generation.
    #[must_use]
    pub fn enable_etag(mut self, enable: bool) -> Self {
        self.enable_etag = enable;
        self
    }

    /// Enable or disable Last-Modified headers.
    #[must_use]
    pub fn enable_last_modified(mut self, enable: bool) -> Self {
        self.enable_last_modified = enable;
        self
    }

    /// Enable or disable directory listing.
    #[must_use]
    pub fn directory_listing(mut self, enable: bool) -> Self {
        self.directory_listing = enable;
        self
    }

    /// Set a custom 404 page.
    #[must_use]
    pub fn not_found_page(mut self, page: impl Into<String>) -> Self {
        self.not_found_page = Some(page.into());
        self
    }

    /// Add an extra header to all responses.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

/// Static file server.
///
/// Serves files from a directory with various security and caching features.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::static_files::StaticFiles;
///
/// let handler = StaticFiles::new("./public")
///     .prefix("/static")
///     .index_file("index.html");
/// ```
#[derive(Debug, Clone)]
pub struct StaticFiles {
    config: StaticFilesConfig,
}

impl StaticFiles {
    /// Create a new static file server for the given directory.
    #[must_use]
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            config: StaticFilesConfig::new(directory),
        }
    }

    /// Create a static file server with full configuration.
    #[must_use]
    pub fn with_config(mut config: StaticFilesConfig) -> Self {
        config.prefix = normalize_prefix(&config.prefix);
        Self { config }
    }

    /// Set the URL path prefix.
    #[must_use]
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.config.prefix = normalize_prefix(&prefix.into());
        self
    }

    /// Set the index file to look for in directories.
    #[must_use]
    pub fn index_file(mut self, file: impl Into<String>) -> Self {
        self.config.index_files = vec![file.into()];
        self
    }

    /// Enable directory listing.
    #[must_use]
    pub fn enable_directory_listing(mut self) -> Self {
        self.config.directory_listing = true;
        self
    }

    /// Enable following symlinks.
    #[must_use]
    pub fn follow_symlinks(mut self) -> Self {
        self.config.follow_symlinks = true;
        self
    }

    /// Serve a GET for an encoded URL path, optionally including a query string.
    ///
    /// Use [`Self::serve_request`] in a handler to honor request headers and
    /// cancellation. Mount with [`crate::AppBuilder::static_files`] to also
    /// participate in the application's routing and middleware.
    #[must_use]
    pub fn serve(&self, request_path: &str) -> Response {
        match Request::from_target(Method::Get, request_path) {
            Ok(request) => self.respond(None, &request),
            Err(_) => self.finish_response(
                Method::Get,
                Response::with_status(StatusCode::FORBIDDEN).body_text("Forbidden: Invalid path"),
            ),
        }
    }

    /// Serve a GET or HEAD using the real request method and conditional headers.
    ///
    /// Files are opened once and streamed in bounded chunks. Disjoint ranges
    /// use multipart/byteranges. HEAD ignores Range and never reads file data.
    /// Uses the already-decoded routing path. An original request target, when
    /// present, must decode to that same path. Construct encoded requests with
    /// [`Request::from_target`]; [`Request::new`] accepts a decoded path.
    #[must_use]
    pub fn serve_request(&self, ctx: &RequestContext, request: &Request) -> Response {
        self.respond(Some(ctx), request)
    }

    pub(crate) fn mount_prefix(&self) -> &str {
        &self.config.prefix
    }

    fn respond(&self, ctx: Option<&RequestContext>, request: &Request) -> Response {
        let response = if matches!(request.method(), Method::Get | Method::Head) {
            self.serve_path(ctx, request)
        } else {
            Response::with_status(StatusCode::METHOD_NOT_ALLOWED)
                .header("allow", b"GET, HEAD".to_vec())
        };
        self.finish_response(request.method(), response)
    }

    fn finish_response(&self, method: Method, mut response: Response) -> Response {
        let conditional_error = matches!(
            response.status(),
            StatusCode::BAD_REQUEST | StatusCode::PRECONDITION_FAILED
        );
        let conditional_metadata = response.status() == StatusCode::NOT_MODIFIED
            || response.status() == StatusCode::PRECONDITION_FAILED;
        let multipart = response.status() == StatusCode::PARTIAL_CONTENT
            && response.headers().iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("content-type")
                    && value.starts_with(b"multipart/byteranges; boundary=")
            });
        for (name, value) in &self.config.extra_headers {
            let field = name.to_ascii_lowercase();
            if (conditional_error
                && matches!(field.as_str(), "cache-control" | "expires" | "content-type"))
                || ((conditional_metadata || conditional_error)
                    && matches!(
                        field.as_str(),
                        "content-type"
                            | "content-encoding"
                            | "content-disposition"
                            | "trailer"
                            | "content-md5"
                            | "content-digest"
                            | "digest"
                    ))
            {
                continue;
            }
            if multipart && name.eq_ignore_ascii_case("content-type") {
                // The configured type is carried by each MIME part.
                continue;
            }
            if !matches!(
                field.as_str(),
                "content-length"
                    | "transfer-encoding"
                    | "content-range"
                    | "accept-ranges"
                    | "etag"
                    | "last-modified"
                    | "location"
                    | "allow"
            ) {
                response = response
                    .remove_header(name)
                    .header(name.clone(), value.as_bytes().to_vec());
            }
        }
        if conditional_error {
            response = response
                .remove_header("cache-control")
                .remove_header("expires")
                .header("cache-control", b"no-store".to_vec());
        }
        let (status, headers, body) = response.into_parts_for_method(method);
        Response::with_status(status)
            .rebuild_with_headers(headers)
            .body(body.unwrap_or(ResponseBody::Empty))
    }

    fn serve_path(&self, ctx: Option<&RequestContext>, request: &Request) -> Response {
        let path = request.path();
        // Route lookup and file selection must use the same decoded path. Raw
        // target validation does not decode a literal '%' in that path again.
        let target_agrees = request.raw_target().is_none_or(|target| {
            let encoded_path = target.split_once('?').map_or(target, |(path, _)| path);
            decode_path(encoded_path).is_some_and(|decoded| decoded == path)
        });
        if !target_agrees || !is_safe_path(path) || !path.starts_with('/') {
            return Response::with_status(StatusCode::FORBIDDEN)
                .body_text("Forbidden: Invalid path");
        }
        let Some(relative) = self.strip_prefix(path) else {
            return Response::with_status(StatusCode::NOT_FOUND).body_text("Not Found");
        };
        let Ok(root) = self.config.directory.canonicalize() else {
            return Response::with_status(StatusCode::NOT_FOUND).body_text("Not Found");
        };
        if !root.is_dir() {
            return Response::with_status(StatusCode::NOT_FOUND).body_text("Not Found");
        }
        let relative = Path::new(relative.trim_start_matches('/'));
        let Some(resolved) = self.resolve_path(&root, relative) else {
            return self.not_found_response(ctx, request, &root);
        };
        if resolved.is_dir() {
            return self.serve_directory(ctx, request, &root, relative, &resolved, path);
        }
        self.serve_file(ctx, request, &resolved, StatusCode::OK)
            .unwrap_or_else(|| self.not_found_response(ctx, request, &root))
    }

    fn strip_prefix<'a>(&self, path: &'a str) -> Option<&'a str> {
        let rest = path.strip_prefix(&self.config.prefix)?;
        (rest.is_empty() || rest.starts_with('/')).then_some(rest)
    }

    /// Resolve every path through the same containment, hidden-file, and symlink policy.
    fn resolve_path(&self, root: &Path, relative: &Path) -> Option<PathBuf> {
        let relative_text = relative.to_str()?;
        if relative.is_absolute()
            || !is_safe_path(relative_text)
            || (!self.config.show_hidden && has_hidden_component(relative))
        {
            return None;
        }
        let mut candidate = root.to_path_buf();
        for component in relative.components() {
            match component {
                std::path::Component::Normal(name) => candidate.push(name),
                std::path::Component::CurDir => continue,
                _ => return None,
            }
            if !self.config.follow_symlinks
                && std::fs::symlink_metadata(&candidate)
                    .ok()?
                    .file_type()
                    .is_symlink()
            {
                return None;
            }
        }
        let canonical = candidate.canonicalize().ok()?;
        let resolved_relative = canonical.strip_prefix(root).ok()?;
        if !self.config.show_hidden && has_hidden_component(resolved_relative) {
            return None;
        }
        Some(canonical)
    }

    fn serve_directory(
        &self,
        ctx: Option<&RequestContext>,
        request: &Request,
        root: &Path,
        relative: &Path,
        directory: &Path,
        request_path: &str,
    ) -> Response {
        for index in &self.config.index_files {
            if Path::new(index).is_absolute() || !is_safe_path(index) {
                continue;
            }
            let Some(path) = self.resolve_path(root, &relative.join(index)) else {
                continue;
            };
            if !path.is_file() {
                continue;
            }
            if !request_path.ends_with('/') {
                return directory_redirect(request, request_path);
            }
            if let Some(response) = self.serve_file(ctx, request, &path, StatusCode::OK) {
                return response;
            }
        }
        if self.config.directory_listing {
            if !request_path.ends_with('/') {
                return directory_redirect(request, request_path);
            }
            return self.generate_directory_listing(
                request,
                root,
                relative,
                directory,
                request_path,
            );
        }
        self.not_found_response(ctx, request, root)
    }

    fn serve_file(
        &self,
        ctx: Option<&RequestContext>,
        request: &Request,
        path: &Path,
        status: StatusCode,
    ) -> Option<Response> {
        let file = open_response_file(path).ok()?;
        let mut stream = FileStream::from_file(file, StreamConfig::default()).ok()?;
        if let Some(ctx) = ctx {
            stream = stream.with_context(ctx.cx().clone());
        }
        let content_type = self
            .config
            .extra_headers
            .iter()
            .rev()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| {
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .map(mime_type_for_extension)
                    .unwrap_or("application/octet-stream")
            });
        Some(serve_file_stream(
            stream,
            Some(request),
            status,
            content_type,
            self.config.enable_etag,
            self.config.enable_last_modified,
        ))
    }

    fn generate_directory_listing(
        &self,
        request: &Request,
        root: &Path,
        relative: &Path,
        directory: &Path,
        request_path: &str,
    ) -> Response {
        let Ok(read_dir) = std::fs::read_dir(directory) else {
            return Response::with_status(StatusCode::NOT_FOUND).body_text("Not Found");
        };
        let mut entries = Vec::new();
        if relative
            .components()
            .any(|part| matches!(part, std::path::Component::Normal(_)))
        {
            entries.push(DirectoryEntry {
                name: "..".to_owned(),
                is_dir: true,
                size: 0,
                modified: None,
            });
        }
        for entry in read_dir.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(path) = self.resolve_path(root, &relative.join(&name)) else {
                continue;
            };
            let Ok(metadata) = path.metadata() else {
                continue;
            };
            if !metadata.is_file() && !metadata.is_dir() {
                continue;
            }
            entries.push(DirectoryEntry {
                name,
                is_dir: metadata.is_dir(),
                size: metadata.len(),
                modified: metadata.modified().ok(),
            });
        }
        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
        let external = format!("{}{}", request.root_path(), encode_path(request_path));
        Response::ok()
            .header("content-type", b"text/html; charset=utf-8".to_vec())
            .body(ResponseBody::Bytes(
                generate_listing_html(&external, &entries).into_bytes(),
            ))
    }

    fn not_found_response(
        &self,
        ctx: Option<&RequestContext>,
        request: &Request,
        root: &Path,
    ) -> Response {
        if let Some(page) = &self.config.not_found_page
            && let Some(path) = self.resolve_path(root, Path::new(page))
            && let Some(response) = self.serve_file(ctx, request, &path, StatusCode::NOT_FOUND)
        {
            return response;
        }
        Response::with_status(StatusCode::NOT_FOUND).body_text("Not Found")
    }
}

/// A mount prefix is a literal, absolute routing path, not a route pattern.
fn normalize_prefix(prefix: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    assert!(
        prefix.is_empty()
            || (prefix.starts_with('/')
                && !prefix.contains("//")
                && !prefix.chars().any(|c| c.is_control()
                    || matches!(c, '\\' | ':' | '?' | '#' | '%' | '{' | '}' | '*'))
                && !prefix.split('/').any(|part| matches!(part, "." | ".."))),
        "static file prefix must be a literal absolute URL path"
    );
    prefix.to_owned()
}

/// Select headers and bytes from one snapshot of the already opened file.
pub(crate) fn serve_file_stream(
    mut stream: FileStream,
    request: Option<&Request>,
    status: StatusCode,
    content_type: &str,
    enable_etag: bool,
    enable_last_modified: bool,
) -> Response {
    let size = stream.file_size();
    let modified = stream.modified();
    let etag = modified
        .filter(|_| enable_etag)
        .map(|time| generate_etag(size, time));
    let last_modified = modified
        .filter(|_| enable_last_modified)
        .map(format_http_date);
    let response_for = |status| {
        let mut response = Response::with_status(status);
        if let Some(etag) = &etag {
            response = response.header("etag", etag.as_bytes().to_vec());
        }
        if let Some(date) = &last_modified {
            response = response.header("last-modified", date.as_bytes().to_vec());
        }
        response
    };

    // Only retrievals negotiate the selected representation. Custom error pages
    // keep their original status regardless of the request preconditions.
    let retrieval = request.filter(|req| {
        status == StatusCode::OK && matches!(req.method(), Method::Get | Method::Head)
    });
    let mut response = if let Some(req) = retrieval {
        match precondition_status(req, etag.as_deref(), modified) {
            Ok(Some(status)) => return conditional_response(response_for(status), status),
            Ok(None) => {}
            Err(error) => return error.into_response(),
        }
        match requested_range(req, size, etag.as_deref(), last_modified.as_deref()) {
            Ok(Some(ranges)) if ranges.len() > 1 => {
                let Some(multipart) = MultipartRanges::new(ranges, size, content_type) else {
                    return Response::with_status(StatusCode::INTERNAL_SERVER_ERROR);
                };
                return response_for(StatusCode::PARTIAL_CONTENT)
                    .header("accept-ranges", b"bytes".to_vec())
                    .header(
                        "content-type",
                        format!("multipart/byteranges; boundary={}", multipart.boundary)
                            .into_bytes(),
                    )
                    .header("content-length", multipart.length.to_string().into_bytes())
                    .body(ResponseBody::try_stream(MultipartFileStream::new(
                        stream, multipart,
                    )));
            }
            Ok(Some(ranges)) => {
                let range = ranges[0];
                if stream.select_range(range.start, range.len()).is_err() {
                    return Response::with_status(StatusCode::INTERNAL_SERVER_ERROR);
                }
                response_for(StatusCode::PARTIAL_CONTENT).header(
                    "content-range",
                    range.content_range_header(size).into_bytes(),
                )
            }
            Ok(None) => response_for(status),
            Err(_) => {
                return response_for(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header("content-range", format!("bytes */{size}").into_bytes())
                    .header("content-length", b"0".to_vec());
            }
        }
    } else {
        response_for(status)
    };
    if status == StatusCode::OK {
        response = response.header("accept-ranges", b"bytes".to_vec());
    }
    response = response
        .header("content-type", content_type.as_bytes().to_vec())
        .header(
            "content-length",
            stream.remaining().to_string().into_bytes(),
        );
    if request.is_some_and(|req| req.method() == Method::Head) || size == 0 {
        return response;
    }
    response.body(ResponseBody::try_stream(stream))
}

/// Evaluate original conditional fields against the already-opened file's
/// metadata before selecting ranges or polling its body stream.
fn precondition_status(
    request: &Request,
    etag: Option<&str>,
    modified: Option<SystemTime>,
) -> Result<Option<StatusCode>, PreconditionError> {
    let conditions = RequestPreconditions::parse(request)?;
    let mut representation = RepresentationValidators::existing();
    if let Some(etag) = etag {
        representation = representation
            .with_etag(etag)
            .expect("generated file ETags use valid entity-tag syntax");
    }
    if let Some(modified) = modified {
        representation = representation.with_last_modified(modified);
    }
    Ok(conditions.evaluate(&representation).status())
}

fn requested_range(
    request: &Request,
    size: u64,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<Option<Vec<ByteRange>>, RangeError> {
    if request.method() != Method::Get {
        return Ok(None);
    }
    let mut range_fields = request.headers().get_all("range");
    let Some(range_field) = range_fields.next() else {
        return Ok(None);
    };
    // Each field carries its own range unit. Repeated fields cannot be treated
    // as one valid byte-range set by selecting whichever happened to be last.
    if range_fields.next().is_some() {
        return Ok(None);
    }
    let Ok(range_header) = std::str::from_utf8(range_field) else {
        return Ok(None);
    };
    let mut if_range_fields = request.headers().get_all("if-range");
    if let Some(condition) = if_range_fields.next() {
        let Ok(condition) = std::str::from_utf8(condition) else {
            return Ok(None);
        };
        if if_range_fields.next().is_some()
            || condition.trim().is_empty()
            || check_if_range(condition, etag, last_modified) != IfRangeResult::ServePartial
        {
            return Ok(None);
        }
    }
    match response_ranges(range_header, size) {
        Ok(ranges) => Ok(Some(ranges)),
        Err(
            error @ (RangeError::NotSatisfiable { .. } | RangeError::MultipleRangesNotSupported),
        ) => Err(error),
        // Unsupported units and invalid syntax receive the complete representation.
        _ => Ok(None),
    }
}

fn directory_redirect(request: &Request, decoded_path: &str) -> Response {
    let mut location = format!("{}{}/", request.root_path(), encode_path(decoded_path));
    if let Some(query) = request.query() {
        location.push('?');
        location.push_str(query);
    }
    Response::with_status(StatusCode::TEMPORARY_REDIRECT).header("location", location.into_bytes())
}

/// Encode bytes using unreserved URI characters, retaining path separators.
fn encode_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    encoded
}

/// Check if any component of a path starts with `.` (hidden file/directory).
fn has_hidden_component(path: &Path) -> bool {
    path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.starts_with('.') && s != "." && s != "..")
    })
}

/// Validate an already-decoded path, including Windows path syntax on Unix.
fn is_safe_path(path: &str) -> bool {
    !path
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | ':'))
        && !path.contains("//")
        && !path.split('/').any(|part| matches!(part, "." | ".."))
}

fn decode_path(encoded: &str) -> Option<String> {
    let decoded = percent_decode(encoded)?;
    is_safe_path(&decoded).then_some(decoded)
}

/// Decode once, rejecting malformed percent escapes and invalid UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_val(*bytes.get(i + 1)?)?;
            let lo = hex_val(*bytes.get(i + 2)?)?;
            decoded_bytes.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded_bytes.push(bytes[i]);
        i += 1;
    }

    String::from_utf8(decoded_bytes).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Metadata validators are weak: they do not claim a content hash or strong identity.
fn generate_etag(size: u64, modified: SystemTime) -> String {
    let (sign, duration) = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => ("", duration),
        Err(error) => ("-", error.duration()),
    };
    format!(
        "W/\"{size:x}-{sign}{:x}-{:x}\"",
        duration.as_secs(),
        duration.subsec_nanos()
    )
}

/// Parse the three HTTP-date forms, ignoring invalid conditional dates.
pub(crate) fn parse_http_date(value: &str) -> Option<i64> {
    let value = value.trim_matches([' ', '\t']);
    if !value.is_ascii() || value.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let decimal = |field: &str, width: usize| {
        if field.len() != width || !field.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        field.parse::<u64>().ok()
    };
    let (day, month, year, time) = if let Some((weekday, rest)) = value.split_once(',') {
        if !rest.starts_with(' ') {
            return None;
        }
        let short_weekday = matches!(
            weekday,
            "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
        );
        let long_weekday = matches!(
            weekday,
            "Monday" | "Tuesday" | "Wednesday" | "Thursday" | "Friday" | "Saturday" | "Sunday"
        );
        let fields: Vec<_> = rest.split_ascii_whitespace().collect();
        match fields.as_slice() {
            [day, month, year, time, "GMT"]
                if short_weekday && rest.len() == 25 && day.len() == 2 =>
            {
                (*day, *month, decimal(year, 4)?, *time)
            }
            [date, time, "GMT"] if long_weekday && rest.len() == 23 => {
                let mut parts = date.split('-');
                let day = parts.next()?;
                let month = parts.next()?;
                let short_year = parts.next()?;
                if day.len() != 2 || parts.next().is_some() {
                    return None;
                }
                let short_year = decimal(short_year, 2)?;
                let current_days = SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_secs()
                    / 86_400;
                let current_year = days_to_date(current_days).0;
                let mut year = (current_year / 100) * 100 + short_year;
                if year > current_year + 50 {
                    year -= 100;
                }
                (day, month, year, *time)
            }
            _ => return None,
        }
    } else {
        // asctime has fixed columns, with a leading space before a single-digit day.
        let bytes = value.as_bytes();
        if bytes.len() != 24 || [3, 7, 10, 19].iter().any(|index| bytes[*index] != b' ') {
            return None;
        }
        let fields: Vec<_> = value.split_ascii_whitespace().collect();
        match fields.as_slice() {
            [weekday, month, day, time, year]
                if matches!(
                    *weekday,
                    "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
                ) =>
            {
                if !matches!(day.len(), 1 | 2) {
                    return None;
                }
                (*day, *month, decimal(year, 4)?, *time)
            }
            _ => return None,
        }
    };
    let month_index = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| *name == month)?;
    let day = decimal(day, day.len())?;
    let month_lengths = [
        31,
        if is_leap_year(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1601..=9999).contains(&year) || day == 0 || day > month_lengths[month_index] {
        return None;
    }
    let mut clock = time.split(':');
    let hour = decimal(clock.next()?, 2)?;
    let minute = decimal(clock.next()?, 2)?;
    let second = decimal(clock.next()?, 2)?;
    if hour > 23 || minute > 59 || second > 59 || clock.next().is_some() {
        return None;
    }
    let years_before = |year: u64| 365 * year + year / 4 - year / 100 + year / 400;
    let days = i64::try_from(years_before(year - 1)).ok()?
        - i64::try_from(years_before(1969)).ok()?
        + i64::try_from(month_lengths[..month_index].iter().sum::<u64>() + day - 1).ok()?;
    Some(days * 86_400 + i64::try_from(hour * 3600 + minute * 60 + second).ok()?)
}

/// Format a SystemTime as an HTTP date (RFC 7231).
fn format_http_date(time: SystemTime) -> String {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => {
            let secs = duration.as_secs();
            let days = secs / 86400;
            let remaining_secs = secs % 86400;
            let hours = remaining_secs / 3600;
            let minutes = (remaining_secs % 3600) / 60;
            let seconds = remaining_secs % 60;

            let day_of_week = ((days + 4) % 7) as usize;
            let day_names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

            let (year, month, day) = days_to_date(days);
            let month_names = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];

            format!(
                "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
                day_names[day_of_week],
                day,
                month_names[(month - 1) as usize],
                year,
                hours,
                minutes,
                seconds
            )
        }
        Err(_) => "Thu, 01 Jan 1970 00:00:00 GMT".to_string(),
    }
}

/// Convert days since UNIX epoch to (year, month, day).
fn days_to_date(days: u64) -> (u64, u64, u64) {
    let mut remaining_days = days;
    let mut year = 1970u64;

    loop {
        let days_in_year = if is_leap_year(year) { 366 } else { 365 };
        if remaining_days < days_in_year {
            break;
        }
        remaining_days -= days_in_year;
        year += 1;
    }

    let leap = is_leap_year(year);
    let month_days: [u64; 12] = if leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };

    let mut month = 1u64;
    for &days_in_month in &month_days {
        if remaining_days < days_in_month {
            break;
        }
        remaining_days -= days_in_month;
        month += 1;
    }

    (year, month, remaining_days + 1)
}

/// Check if a year is a leap year.
fn is_leap_year(year: u64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// Directory entry for listing.
struct DirectoryEntry {
    name: String,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
}

/// Generate HTML for directory listing.
fn generate_listing_html(path: &str, entries: &[DirectoryEntry]) -> String {
    let mut html = String::new();

    html.push_str("<!DOCTYPE html>\n<html>\n<head>\n");
    html.push_str("<meta charset=\"utf-8\">\n");
    html.push_str(&format!("<title>Index of {}</title>\n", escape_html(path)));
    html.push_str("<style>\n");
    html.push_str("body { font-family: monospace; margin: 20px; }\n");
    html.push_str("h1 { border-bottom: 1px solid #ccc; padding-bottom: 10px; }\n");
    html.push_str("table { border-collapse: collapse; width: 100%; }\n");
    html.push_str("th, td { text-align: left; padding: 8px; border-bottom: 1px solid #eee; }\n");
    html.push_str("th { background: #f5f5f5; }\n");
    html.push_str("a { text-decoration: none; color: #0066cc; }\n");
    html.push_str("a:hover { text-decoration: underline; }\n");
    html.push_str(".dir { font-weight: bold; }\n");
    html.push_str(".size { text-align: right; }\n");
    html.push_str("</style>\n");
    html.push_str("</head>\n<body>\n");

    html.push_str(&format!("<h1>Index of {}</h1>\n", escape_html(path)));
    html.push_str("<table>\n");
    html.push_str("<tr><th>Name</th><th>Size</th><th>Modified</th></tr>\n");

    for entry in entries {
        let href = if entry.name == ".." {
            parent_path(path)
        } else if entry.is_dir {
            format!(
                "{}/{}/",
                path.trim_end_matches('/'),
                encode_path(&entry.name)
            )
        } else {
            format!(
                "{}/{}",
                path.trim_end_matches('/'),
                encode_path(&entry.name)
            )
        };

        let class = if entry.is_dir { " class=\"dir\"" } else { "" };
        let display_name = if entry.is_dir {
            format!("{}/", &entry.name)
        } else {
            entry.name.clone()
        };

        let size_str = if entry.is_dir {
            "-".to_string()
        } else {
            format_size(entry.size)
        };

        let modified_str = entry
            .modified
            .map(format_http_date)
            .unwrap_or_else(|| "-".to_string());

        html.push_str(&format!(
            "<tr><td{}><a href=\"{}\">{}</a></td><td class=\"size\">{}</td><td>{}</td></tr>\n",
            class,
            escape_html(&href),
            escape_html(&display_name),
            size_str,
            modified_str
        ));
    }

    html.push_str("</table>\n");
    html.push_str("<hr>\n<p>fastapi_rust static file server</p>\n");
    html.push_str("</body>\n</html>");

    html
}

/// Get the parent path.
fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(pos) if pos > 0 => format!("{}/", &trimmed[..pos]),
        _ => "/".to_string(),
    }
}

/// Escape HTML special characters.
fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Format file size for display.
#[allow(clippy::cast_precision_loss)]
fn format_size(size: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;

    if size >= GB {
        format!("{:.1}G", size as f64 / GB as f64)
    } else if size >= MB {
        format!("{:.1}M", size as f64 / MB as f64)
    } else if size >= KB {
        format!("{:.1}K", size as f64 / KB as f64)
    } else {
        format!("{}", size)
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(label: &str) -> PathBuf {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "fr-static-{label}-{}-{nonce:x}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn request(
        files: &StaticFiles,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Response {
        let context = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut request = Request::from_target(method, path).unwrap();
        for (name, value) in headers {
            request
                .headers_mut()
                .insert(*name, value.as_bytes().to_vec());
        }
        files.serve_request(&context, &request)
    }

    fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers()
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| std::str::from_utf8(value).ok())
    }

    fn request_fields(
        files: &StaticFiles,
        method: Method,
        path: &str,
        fields: &[(&str, &[u8])],
        combined: bool,
    ) -> Response {
        let context = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut request = Request::from_target(method, path).unwrap();
        for (name, value) in fields {
            if combined {
                request
                    .headers_mut()
                    .append_with_separator(*name, value.to_vec(), b", ");
            } else {
                request.headers_mut().append(*name, value.to_vec());
            }
        }
        files.serve_request(&context, &request)
    }

    fn body_bytes(response: Response) -> Vec<u8> {
        match response.into_parts().2 {
            ResponseBody::Empty => Vec::new(),
            ResponseBody::Bytes(bytes) => bytes,
            ResponseBody::Stream(mut stream) => futures_executor::block_on(async move {
                let mut bytes = Vec::new();
                while let Some(chunk) =
                    std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
                {
                    bytes.extend(chunk.expect("file stream must finish successfully"));
                }
                bytes
            }),
        }
    }

    #[test]
    fn files_stream_and_head_keeps_representation_headers_without_a_body() {
        let root = fixture("stream");
        let content: Vec<u8> = (0..150_003)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        std::fs::write(root.join("large.txt"), &content).unwrap();
        std::fs::write(root.join("empty.txt"), []).unwrap();
        let files = StaticFiles::new(&root).prefix("/assets/");
        let response = files.serve("/assets/large.txt");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(matches!(response.body_ref(), ResponseBody::Stream(_)));
        assert_eq!(header(&response, "content-length"), Some("150003"));
        assert_eq!(header(&response, "accept-ranges"), Some("bytes"));
        let etag = header(&response, "etag").unwrap().to_owned();
        assert!(etag.starts_with("W/\""));
        assert_eq!(body_bytes(response), content);

        let head = request(
            &files,
            Method::Head,
            "/assets/large.txt",
            &[("range", "bytes=0-1")],
        );
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(header(&head, "content-length"), Some("150003"));
        assert_eq!(header(&head, "etag"), Some(etag.as_str()));
        assert_eq!(header(&head, "content-range"), None);
        assert!(matches!(head.body_ref(), ResponseBody::Empty));

        let empty = files.serve("/assets/empty.txt");
        assert_eq!(empty.status(), StatusCode::OK);
        assert_eq!(header(&empty, "content-length"), Some("0"));
        assert!(body_bytes(empty).is_empty());
        let empty_range = request(
            &files,
            Method::Get,
            "/assets/empty.txt",
            &[("range", "bytes=0-")],
        );
        assert_eq!(empty_range.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(header(&empty_range, "content-range"), Some("bytes */0"));
    }

    #[test]
    fn single_ranges_and_if_range_select_exact_file_bytes() {
        let root = fixture("ranges");
        std::fs::write(root.join("data.txt"), b"0123456789").unwrap();
        let files = StaticFiles::new(&root);
        for (range, expected, content_range) in [
            ("bytes=0-2", "012", "bytes 0-2/10"),
            ("bytes=7-", "789", "bytes 7-9/10"),
            ("bytes=-3", "789", "bytes 7-9/10"),
            ("bytes=8-999", "89", "bytes 8-9/10"),
            ("bytes=0-1,2-3", "0123", "bytes 0-3/10"),
        ] {
            let response = request(&files, Method::Get, "/data.txt", &[("range", range)]);
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "{range}");
            assert_eq!(header(&response, "content-range"), Some(content_range));
            assert_eq!(
                header(&response, "content-length")
                    .unwrap()
                    .parse::<usize>()
                    .unwrap(),
                expected.len()
            );
            assert_eq!(body_bytes(response), expected.as_bytes());
        }
        let invalid = request(&files, Method::Get, "/data.txt", &[("range", "bytes=99-")]);
        assert_eq!(invalid.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(header(&invalid, "content-range"), Some("bytes */10"));
        assert!(body_bytes(invalid).is_empty());
        for range in ["items=0-1", "bytes=bad"] {
            let response = request(&files, Method::Get, "/data.txt", &[("range", range)]);
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_bytes(response), b"0123456789");
        }
        let base = files.serve("/data.txt");
        let modified = header(&base, "last-modified").unwrap().to_owned();
        let etag = header(&base, "etag").unwrap().to_owned();
        for condition in ["", "\"different\"", etag.as_str()] {
            let response = request(
                &files,
                Method::Get,
                "/data.txt",
                &[("range", "bytes=0-1"), ("if-range", condition)],
            );
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_bytes(response), b"0123456789");
        }
        let response = request(
            &files,
            Method::Get,
            "/data.txt",
            &[("range", "bytes=0-1"), ("if-range", &modified)],
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(body_bytes(response), b"01");
    }

    #[test]
    fn mounted_disjoint_ranges_have_exact_mime_framing_and_part_media_type() {
        let root = fixture("multipart-ranges");
        std::fs::write(root.join("sample.txt"), b"0123456789").unwrap();
        let files = StaticFiles::with_config(
            StaticFilesConfig::new(&root).header("Content-Type", "application/x-sample"),
        );
        let response = request(
            &files,
            Method::Get,
            "/sample.txt",
            &[("range", "bytes=7-8,0-1")],
        );
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(header(&response, "content-range"), None);
        assert_eq!(header(&response, "accept-ranges"), Some("bytes"));
        let boundary = header(&response, "content-type")
            .unwrap()
            .strip_prefix("multipart/byteranges; boundary=")
            .unwrap();
        let expected = format!(
            "--{boundary}\r\nContent-Type: application/x-sample\r\nContent-Range: bytes 7-8/10\r\n\r\n78\r\n--{boundary}\r\nContent-Type: application/x-sample\r\nContent-Range: bytes 0-1/10\r\n\r\n01\r\n--{boundary}--\r\n"
        );
        assert_eq!(
            header(&response, "content-length")
                .unwrap()
                .parse::<usize>()
                .unwrap(),
            expected.len()
        );
        assert_eq!(body_bytes(response), expected.as_bytes());
    }

    #[test]
    fn conditional_requests_preserve_cache_headers_and_obey_precedence() {
        let root = fixture("cache");
        std::fs::write(root.join("file.txt"), b"cached").unwrap();
        let files = StaticFiles::with_config(
            StaticFilesConfig::new(&root)
                .header("cache-control", "public, max-age=60")
                .header("content-length", "999")
                .header("etag", "\"incorrect\""),
        );
        let base = files.serve("/file.txt");
        let etag = header(&base, "etag").unwrap().to_owned();
        let modified = header(&base, "last-modified").unwrap().to_owned();
        assert_eq!(header(&base, "content-length"), Some("6"));
        assert_ne!(etag, "\"incorrect\"");
        let etag_list = format!("\"other\", {}", etag.strip_prefix("W/").unwrap());
        let cached = request(
            &files,
            Method::Get,
            "/file.txt",
            &[("if-none-match", &etag_list), ("range", "bytes=999-")],
        );
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(header(&cached, "etag"), Some(etag.as_str()));
        assert_eq!(header(&cached, "last-modified"), Some(modified.as_str()));
        assert_eq!(header(&cached, "cache-control"), Some("public, max-age=60"));
        assert!(body_bytes(cached).is_empty());
        let unchanged = request(
            &files,
            Method::Head,
            "/file.txt",
            &[("if-modified-since", &modified)],
        );
        assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
        assert!(body_bytes(unchanged).is_empty());
        let stale = "Thu, 01 Jan 1970 00:00:00 GMT";
        let future = "Fri, 31 Dec 9999 23:59:59 GMT";
        for headers in [
            vec![
                ("if-none-match", "\"other\""),
                ("if-modified-since", future),
            ],
            vec![("if-match", "*"), ("if-unmodified-since", stale)],
            vec![("if-modified-since", "Fri, 99 Dec 9999 23:59:59 GMT")],
        ] {
            let response = request(&files, Method::Get, "/file.txt", &headers);
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(body_bytes(response), b"cached");
        }
        for headers in [
            vec![("if-match", etag.as_str())],
            vec![("if-unmodified-since", stale)],
        ] {
            let response = request(&files, Method::Get, "/file.txt", &headers);
            assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
            assert!(body_bytes(response).is_empty());
        }
        let disabled = StaticFiles::with_config(
            StaticFilesConfig::new(&root)
                .enable_etag(false)
                .enable_last_modified(false),
        );
        let response = request(
            &disabled,
            Method::Get,
            "/file.txt",
            &[("if-none-match", "*")],
        );
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(header(&response, "etag"), None);
        assert_eq!(header(&response, "last-modified"), None);
    }

    #[test]
    fn file_conditionals_use_all_original_entity_tag_fields_before_selecting_ranges() {
        let root = fixture("repeated-validators");
        std::fs::write(root.join("file.txt"), b"cached").unwrap();
        let files = StaticFiles::with_config(
            StaticFilesConfig::new(&root).header("cache-control", "public, max-age=60"),
        );
        let base = files.serve("/file.txt");
        let etag = header(&base, "etag").unwrap().to_owned();
        let modified = header(&base, "last-modified").unwrap().to_owned();
        for method in [Method::Get, Method::Head] {
            for combined in [false, true] {
                for tags in [
                    [etag.as_bytes(), b"\"another,tag\""],
                    [b"\"another,tag\"".as_slice(), etag.as_bytes()],
                ] {
                    let response = request_fields(
                        &files,
                        method,
                        "/file.txt",
                        &[
                            ("If-None-Match", tags[0]),
                            ("if-none-match", tags[1]),
                            ("range", b"bytes=999-"),
                        ],
                        combined,
                    );
                    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
                    assert_eq!(header(&response, "etag"), Some(etag.as_str()));
                    assert_eq!(header(&response, "last-modified"), Some(modified.as_str()));
                    assert_eq!(
                        header(&response, "cache-control"),
                        Some("public, max-age=60")
                    );
                    assert_eq!(header(&response, "content-range"), None);
                    assert_eq!(header(&response, "content-length"), None);
                    assert!(body_bytes(response).is_empty());
                }
            }
        }
    }

    #[test]
    fn file_date_conditionals_ignore_repeated_fields_in_either_storage_mode() {
        let root = fixture("repeated-dates");
        std::fs::write(root.join("file.txt"), b"cached").unwrap();
        let files = StaticFiles::new(&root);
        let base = files.serve("/file.txt");
        let modified = header(&base, "last-modified").unwrap().to_owned();
        let stale = b"Thu, 01 Jan 1970 00:00:00 GMT".as_slice();
        for combined in [false, true] {
            for (name, date) in [
                ("if-modified-since", modified.as_bytes()),
                ("if-unmodified-since", stale),
            ] {
                let response = request_fields(
                    &files,
                    Method::Get,
                    "/file.txt",
                    &[(name, date), (name, date)],
                    combined,
                );
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(body_bytes(response), b"cached");
            }
        }
        let response = request_fields(
            &files,
            Method::Get,
            "/file.txt",
            &[("if-modified-since", b"\xff")],
            false,
        );
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn file_entity_tag_syntax_is_byte_correct_and_errors_do_not_replace_custom_404s() {
        let root = fixture("conditional-syntax");
        std::fs::write(root.join("file.txt"), b"cached").unwrap();
        std::fs::write(root.join("404.txt"), b"custom missing").unwrap();
        let files = StaticFiles::with_config(StaticFilesConfig {
            not_found_page: Some("404.txt".into()),
            ..StaticFilesConfig::new(&root)
        });
        for malformed in [b"\"unterminated".as_slice(), b"*, \"tag\"", b"w/\"tag\""] {
            let response = request_fields(
                &files,
                Method::Get,
                "/file.txt",
                &[("if-none-match", malformed), ("range", b"bytes=0-1")],
                false,
            );
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let missing = request_fields(
                &files,
                Method::Get,
                "/missing.txt",
                &[("if-none-match", malformed)],
                false,
            );
            assert_eq!(missing.status(), StatusCode::NOT_FOUND);
            assert_eq!(body_bytes(missing), b"custom missing");
        }
        for opaque in [b"\"comma,tag\"".as_slice(), b"\"backslash\\\"", b"\"\xff\""] {
            let response = request_fields(
                &files,
                Method::Get,
                "/file.txt",
                &[("if-none-match", opaque)],
                false,
            );
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    #[test]
    fn ambiguous_or_invalid_if_range_returns_the_complete_file() {
        let root = fixture("ambiguous-if-range");
        std::fs::write(root.join("file.txt"), b"0123456789").unwrap();
        let files = StaticFiles::new(&root);
        let base = files.serve("/file.txt");
        let modified = header(&base, "last-modified").unwrap().to_owned();
        for combined in [false, true] {
            for fields in [
                vec![
                    ("range", b"bytes=0-1".as_slice()),
                    ("if-range", modified.as_bytes()),
                    ("if-range", modified.as_bytes()),
                ],
                vec![("range", b"bytes=0-1".as_slice()), ("if-range", b"\xff")],
                vec![("range", b"bytes=0-1".as_slice()), ("range", b"bytes=2-3")],
            ] {
                let response = request_fields(&files, Method::Get, "/file.txt", &fields, combined);
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(header(&response, "content-range"), None);
                assert_eq!(body_bytes(response), b"0123456789");
            }
        }
    }

    #[test]
    fn file_preconditions_keep_existence_and_known_mtime_without_emitting_validators() {
        let root = fixture("disabled-validator-fields");
        std::fs::write(root.join("file.txt"), b"cached").unwrap();
        let files = StaticFiles::with_config(
            StaticFilesConfig::new(&root)
                .enable_etag(false)
                .enable_last_modified(false),
        );
        for (condition, value, expected) in [
            ("if-match", "*", StatusCode::OK),
            ("if-none-match", "*", StatusCode::NOT_MODIFIED),
            (
                "if-unmodified-since",
                "Thu, 01 Jan 1970 00:00:00 GMT",
                StatusCode::PRECONDITION_FAILED,
            ),
        ] {
            let response = request(&files, Method::Get, "/file.txt", &[(condition, value)]);
            assert_eq!(response.status(), expected);
            assert_eq!(header(&response, "etag"), None);
            assert_eq!(header(&response, "last-modified"), None);
        }
    }

    #[test]
    fn conditional_file_errors_cannot_inherit_public_freshness_or_payload_headers() {
        let root = fixture("conditional-cache-policy");
        let path = root.join("file.txt");
        std::fs::write(&path, b"cached").unwrap();
        let files = StaticFiles::with_config(
            StaticFilesConfig::new(&root)
                .header("cache-control", "public, max-age=60")
                .header("expires", "Fri, 31 Dec 9999 23:59:59 GMT")
                .header("content-type", "application/x-file")
                .header("content-disposition", "attachment")
                .header("x-content-type-options", "nosniff"),
        );
        for (name, value, expected) in [
            ("if-match", "\"other\"", StatusCode::PRECONDITION_FAILED),
            ("if-none-match", "\"unterminated", StatusCode::BAD_REQUEST),
        ] {
            let response = request(&files, Method::Get, "/file.txt", &[(name, value)]);
            assert_eq!(response.status(), expected);
            assert_eq!(header(&response, "cache-control"), Some("no-store"));
            assert_eq!(header(&response, "expires"), None);
            assert_eq!(header(&response, "content-disposition"), None);
            assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
            if expected == StatusCode::BAD_REQUEST {
                assert_eq!(header(&response, "content-type"), Some("application/json"));
            } else {
                assert_eq!(header(&response, "content-type"), None);
                assert!(body_bytes(response).is_empty());
            }
        }
        let base = files.serve("/file.txt");
        let etag = header(&base, "etag").unwrap().to_owned();
        let response = request(
            &files,
            Method::Get,
            "/file.txt",
            &[("if-none-match", &etag)],
        );
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            header(&response, "cache-control"),
            Some("public, max-age=60")
        );
        assert_eq!(
            header(&response, "expires"),
            Some("Fri, 31 Dec 9999 23:59:59 GMT")
        );
        assert_eq!(header(&response, "content-type"), None);
        assert_eq!(header(&response, "content-disposition"), None);

        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut request = Request::from_target(Method::Get, "/download").unwrap();
        request
            .headers_mut()
            .insert("if-match", b"\"other\"".to_vec());
        let download = crate::FileResponse::new(path)
            .download_as("file.txt")
            .into_response_with_context(&ctx, &request);
        assert_eq!(download.status(), StatusCode::PRECONDITION_FAILED);
        assert_eq!(header(&download, "cache-control"), Some("no-store"));
        assert_eq!(header(&download, "content-disposition"), None);
        assert!(body_bytes(download).is_empty());
    }

    #[test]
    fn encoded_paths_are_decoded_once_and_mount_boundaries_are_enforced() {
        let parent = fixture("paths");
        let root = parent.join(".site");
        std::fs::create_dir_all(root.join("%2e%2e")).unwrap();
        std::fs::create_dir_all(root.join("public/.secret")).unwrap();
        std::fs::write(root.join("hello world.txt"), b"hello").unwrap();
        std::fs::write(root.join("%2e%2e/file.txt"), b"literal percent").unwrap();
        std::fs::write(root.join("public/.secret/file.txt"), b"secret").unwrap();
        std::fs::write(root.join(".hidden"), b"hidden").unwrap();
        let files = StaticFiles::new(&root).prefix("/assets");
        assert_eq!(
            body_bytes(files.serve("/assets/hello%20world.txt")),
            b"hello"
        );
        assert_eq!(
            body_bytes(files.serve("/assets/%252e%252e/file.txt")),
            b"literal percent"
        );

        // Both HTTP transports retain the encoded target alongside the decoded
        // routing path. Direct callers can supply a decoded path without one.
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut req = Request::new(Method::Get, "/assets/%2e%2e/file.txt");
        assert_eq!(
            body_bytes(files.serve_request(&ctx, &req)),
            b"literal percent"
        );
        req.set_raw_target("/assets/%252e%252e/file.txt");
        assert_eq!(
            body_bytes(files.serve_request(&ctx, &req)),
            b"literal percent"
        );
        for path in [
            "/assets/../outside",
            "/assets/./hello%20world.txt",
            "/assets/%2e/hello%20world.txt",
            "/assets//hello%20world.txt",
            "/assets/%2e%2e/outside",
            "/assets/..%2Foutside",
            "/assets/%2e%2e%5coutside",
            "/assets/C%3A/secret",
            "/assets/file%00.txt",
            "/assets/%FF",
            "/assets/%2",
            "/assets/%GG",
            "//assets/hello%20world.txt",
        ] {
            assert_eq!(files.serve(path).status(), StatusCode::FORBIDDEN, "{path}");
        }
        for path in [
            "/assets2/hello%20world.txt",
            "/other/hello%20world.txt",
            "/assets/.hidden",
            "/assets/public/.secret/file.txt",
        ] {
            assert_eq!(files.serve(path).status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[test]
    fn directories_and_custom_error_pages_use_the_same_path_policy() {
        let root = fixture("pages");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/index.html"), b"<h1>Docs</h1>").unwrap();
        std::fs::write(root.join("404.html"), b"custom missing").unwrap();
        let files = StaticFiles::with_config(
            StaticFilesConfig::new(&root)
                .prefix("/assets")
                .not_found_page("404.html")
                .header("x-static", "yes"),
        );
        let redirect = files.serve("/assets/docs?next=a%26b");
        assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            header(&redirect, "location"),
            Some("/assets/docs/?next=a%26b")
        );
        assert_eq!(header(&redirect, "x-static"), Some("yes"));
        assert_eq!(body_bytes(files.serve("/assets/docs/")), b"<h1>Docs</h1>");
        let missing = request(
            &files,
            Method::Get,
            "/assets/missing",
            &[("if-none-match", "*"), ("range", "bytes=0-1")],
        );
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_bytes(missing), b"custom missing");
        let head = request(&files, Method::Head, "/assets/missing", &[]);
        assert_eq!(head.status(), StatusCode::NOT_FOUND);
        assert_eq!(header(&head, "content-length"), Some("14"));
        assert!(body_bytes(head).is_empty());
        let invalid = StaticFiles::with_config(
            StaticFilesConfig::new(&root)
                .not_found_page("../outside")
                .index_files(vec!["../404.html".to_owned()]),
        );
        assert_eq!(body_bytes(invalid.serve("/docs/")), b"Not Found");
        let unsupported = request(&files, Method::Post, "/assets/docs/", &[]);
        assert_eq!(unsupported.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(header(&unsupported, "allow"), Some("GET, HEAD"));
    }

    #[cfg(unix)]
    #[test]
    fn directory_listing_escapes_html_and_encodes_links_without_escaping_mount() {
        let root = fixture("listing");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        for name in ["<img onerror=x>.txt", "a?b#c%.txt", "café.txt", ".hidden"] {
            std::fs::write(root.join(name), name).unwrap();
        }
        let files = StaticFiles::new(&root)
            .prefix("/assets")
            .enable_directory_listing();
        let response = files.serve("/assets/");
        assert_eq!(response.status(), StatusCode::OK);
        let html = String::from_utf8(body_bytes(response)).unwrap();
        assert!(!html.contains("<img onerror=x>"));
        assert!(html.contains("&lt;img onerror=x&gt;.txt"));
        assert!(html.contains("href=\"/assets/%3Cimg%20onerror%3Dx%3E.txt\""));
        assert!(html.contains("href=\"/assets/a%3Fb%23c%25.txt\""));
        assert!(html.contains("href=\"/assets/caf%C3%A9.txt\""));
        assert!(!html.contains(".hidden"));
        assert!(!html.contains(">../</a>"));
        assert_eq!(
            body_bytes(files.serve("/assets/a%3Fb%23c%25.txt")),
            b"a?b#c%.txt"
        );
        let sub = String::from_utf8(body_bytes(files.serve("/assets/sub/"))).unwrap();
        assert!(sub.contains("href=\"/assets/\">../</a>"));
        let head = request(&files, Method::Head, "/assets/", &[]);
        assert_eq!(
            header(&head, "content-length")
                .unwrap()
                .parse::<usize>()
                .unwrap(),
            html.len()
        );
        assert!(body_bytes(head).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_policy_covers_parents_indexes_errors_and_listings() {
        use std::os::unix::fs::symlink;
        let parent = fixture("links");
        let root = parent.join("site");
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::create_dir_all(root.join("indexed")).unwrap();
        std::fs::create_dir_all(root.join(".private")).unwrap();
        std::fs::write(root.join("real/data.txt"), b"inside").unwrap();
        std::fs::write(root.join(".private/data.txt"), b"hidden").unwrap();
        std::fs::write(parent.join("outside.txt"), b"outside").unwrap();
        symlink(root.join("real/data.txt"), root.join("alias.txt")).unwrap();
        symlink(root.join("real"), root.join("alias-dir")).unwrap();
        symlink(parent.join("outside.txt"), root.join("escape.txt")).unwrap();
        symlink(
            root.join(".private/data.txt"),
            root.join("hidden-alias.txt"),
        )
        .unwrap();
        symlink(root.join("real/data.txt"), root.join("indexed/index.html")).unwrap();
        let files =
            StaticFiles::with_config(StaticFilesConfig::new(&root).not_found_page("alias.txt"));
        for path in [
            "/alias.txt",
            "/alias-dir/data.txt",
            "/escape.txt",
            "/indexed/",
            "/missing",
        ] {
            let response = files.serve(path);
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(body_bytes(response), b"Not Found", "{path}");
        }
        let listing = StaticFiles::new(&root).enable_directory_listing();
        let html = String::from_utf8(body_bytes(listing.serve("/"))).unwrap();
        assert!(!html.contains("alias.txt"));
        assert!(!html.contains("alias-dir"));
        assert!(!html.contains("escape.txt"));
        let follow = StaticFiles::new(&root).follow_symlinks();
        assert_eq!(body_bytes(follow.serve("/alias.txt")), b"inside");
        assert_eq!(body_bytes(follow.serve("/alias-dir/data.txt")), b"inside");
        assert_eq!(body_bytes(follow.serve("/indexed/")), b"inside");
        for path in ["/escape.txt", "/hidden-alias.txt"] {
            assert_eq!(follow.serve(path).status(), StatusCode::NOT_FOUND);
        }
        let _socket = std::os::unix::net::UnixListener::bind(root.join("socket")).unwrap();
        assert_eq!(follow.serve("/socket").status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn streamed_response_retains_the_opened_file_when_path_is_replaced() {
        let root = fixture("handle");
        let path = root.join("data.txt");
        std::fs::write(&path, b"original").unwrap();
        let files = StaticFiles::new(&root);
        let response = files.serve("/data.txt");
        assert!(matches!(response.body_ref(), ResponseBody::Stream(_)));
        std::fs::rename(&path, root.join("previous.txt")).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        assert_eq!(body_bytes(response), b"original");
        assert_eq!(body_bytes(files.serve("/data.txt")), b"replacement");
    }

    #[test]
    fn conditional_dates_validate_calendar_values_and_legacy_forms() {
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 1994"),
            Some(784_111_777)
        );
        for invalid in [
            "Wed, 29 Feb 2023 00:00:00 GMT",
            "Thu, 01 Jan 1970 25:00:00 GMT",
            "Thu, 01 Jan 1970 00:00:00 GMT extra",
            "Thu, 01 Jan 1970 00:00:00 UTC",
            "Sun, +6 Nov 1994 08:49:37 GMT",
            "Sun, 006 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 01994 08:49:37 GMT",
            "Sun, 06 Nov 1994 +8:49:37 GMT",
            "Sun, 06 Nov 1994 8:49:37 GMT",
            "Sun, 06 Nov 1994 08:9:37 GMT",
            "Sun, 06 Nov 1994 08:49:7 GMT",
            "Sunday, +6-Nov-94 08:49:37 GMT",
            "Sunday, 06-Nov-+4 08:49:37 GMT",
            "Sunday, 06 Nov 1994 08:49:37 GMT",
            "Sun, 06-Nov-94 08:49:37 GMT",
            "Sun  Nov 6 08:49:37 1994",
            "Sun Nov 6 08:49:37 1994",
            "Sun,\t06 Nov 1994 08:49:37 GMT",
            "\nSun, 06 Nov 1994 08:49:37 GMT",
            "\u{a0}Sun, 06 Nov 1994 08:49:37 GMT",
        ] {
            assert!(parse_http_date(invalid).is_none(), "{invalid}");
        }
    }

    #[cfg(feature = "testing")]
    #[test]
    fn app_mount_runs_middleware_preserves_route_priority_and_stays_out_of_openapi() {
        use crate::testing::TestClient;
        use crate::{App, AppConfig, OpenApiConfig};

        let root = fixture("mount");
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("hello world.txt"), b"mounted file").unwrap();
        std::fs::write(root.join("health"), b"file shadowed by route").unwrap();
        std::fs::write(root.join("private.txt"), b"must never be served").unwrap();
        std::fs::write(root.join("docs/index.html"), b"index").unwrap();
        let app = App::builder()
            .config(AppConfig::default().root_path("/gateway"))
            .openapi(OpenApiConfig::new())
            .middleware(crate::middleware::RequestIdMiddleware::new())
            .static_files(
                StaticFiles::new(&root)
                    .prefix("/assets")
                    .enable_directory_listing(),
            )
            .get("/assets/health", |_, _| async {
                Response::ok().body_text("route")
            })
            .get("/assets/private.txt", |_, _| async {
                Response::with_status(StatusCode::FORBIDDEN).body_text("blocked")
            })
            .get("/assets/api/{id}", |_, _| async {
                Response::ok().body_text("parameter route")
            })
            .build();
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        assert!(spec["paths"].get("/assets").is_none());
        assert!(
            spec["paths"]
                .as_object()
                .unwrap()
                .keys()
                .all(|path| !path.contains("static_path"))
        );
        assert!(spec["paths"].get("/assets/health").is_some());
        let client = TestClient::new(app);
        let response = client.get("/assets/hello%20world.txt").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text(), "mounted file");
        assert!(response.header("x-request-id").is_some());
        let listing = client.get("/assets/").send();
        assert!(
            listing
                .text()
                .contains("href=\"/gateway/assets/hello%20world.txt\"")
        );
        assert!(!listing.text().contains(">../</a>"));
        let head = client.head("/assets/hello%20world.txt").send();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.header_str("content-length"), Some("12"));
        assert!(head.bytes().is_empty());
        assert_eq!(client.get("/assets/health").send().text(), "route");
        for target in [
            "/assets/private.txt",
            "/assets/private%2Etxt",
            "/assets/%70rivate.txt",
            "/assets%2Fprivate.txt",
        ] {
            let denied = client.get(target).send();
            assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{target}");
            assert_eq!(denied.text(), "blocked", "{target}");
        }
        for target in [
            "/assets/./private.txt",
            "/assets/%2e/private.txt",
            "/assets//private.txt",
        ] {
            assert_eq!(
                client.get(target).send().status(),
                StatusCode::FORBIDDEN,
                "{target}"
            );
        }
        assert_eq!(client.get("/assets/api/7").send().text(), "parameter route");
        let redirect = client.get("/assets/docs?next=a%26b").send();
        assert_eq!(redirect.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            redirect.header_str("location"),
            Some("/gateway/assets/docs/?next=a%26b")
        );
        assert_eq!(client.get("/assets/docs/").send().text(), "index");
        assert_eq!(
            client.get("/assets2/hello%20world.txt").send().status(),
            StatusCode::NOT_FOUND
        );
        let unsupported = client.post("/assets/hello%20world.txt").send();
        assert_eq!(unsupported.status(), StatusCode::METHOD_NOT_ALLOWED);
        let allowed = unsupported.header_str("allow").unwrap();
        assert!(allowed.contains("GET") && allowed.contains("HEAD"));
        let options = client.options("/assets/hello%20world.txt").send();
        assert_eq!(options.status(), StatusCode::NO_CONTENT);
        assert!(options.header_str("allow").unwrap().contains("OPTIONS"));
    }

    #[test]
    fn safe_path_normal() {
        assert!(is_safe_path("/static/css/style.css"));
        assert!(is_safe_path("/images/logo.png"));
        assert!(is_safe_path("/"));
        assert!(is_safe_path(""));
    }

    #[test]
    fn safe_path_traversal_blocked() {
        assert!(!is_safe_path("/../etc/passwd"));
        assert!(!is_safe_path("/static/../../../etc/passwd"));
        assert!(!is_safe_path(".."));
        assert!(!is_safe_path("/.."));
    }

    #[test]
    fn safe_path_encoded_traversal_blocked() {
        assert!(decode_path("/%2e%2e/etc/passwd").is_none());
        assert!(decode_path("/static/%2e%2e/%2e%2e/etc/passwd").is_none());
    }

    #[test]
    fn safe_path_allows_double_dots_in_filename() {
        // Legitimate filenames with double dots should be allowed
        assert!(is_safe_path("/files/test..data.txt"));
        assert!(is_safe_path("/files/archive..tar.gz"));
        assert!(is_safe_path("/files/version..1.2.txt"));
    }

    #[test]
    fn safe_path_null_byte_blocked() {
        assert!(!is_safe_path("/static/file\0.txt"));
    }

    #[test]
    fn percent_decode_works() {
        assert_eq!(percent_decode("%2e%2e").as_deref(), Some(".."));
        assert_eq!(percent_decode("%2F").as_deref(), Some("/"));
        assert_eq!(
            percent_decode("hello%20world").as_deref(),
            Some("hello world")
        );
        assert_eq!(percent_decode("normal").as_deref(), Some("normal"));
        assert!(percent_decode("%FF").is_none());
        assert!(percent_decode("%2").is_none());
        assert!(percent_decode("%GG").is_none());
    }

    #[test]
    fn etag_generation() {
        let etag = generate_etag(13, std::time::UNIX_EPOCH);
        assert!(etag.starts_with("W/\""));
        assert!(etag.ends_with('"'));
        assert_eq!(etag, "W/\"d-0-0\"");
    }

    #[test]
    fn etag_deterministic() {
        let etag1 = generate_etag(9, std::time::UNIX_EPOCH);
        let etag2 = generate_etag(9, std::time::UNIX_EPOCH);
        assert_eq!(etag1, etag2);
    }

    #[test]
    fn etag_changes_with_size_or_subsecond_modification() {
        let original = generate_etag(9, std::time::UNIX_EPOCH);
        assert_ne!(original, generate_etag(10, std::time::UNIX_EPOCH));
        assert_ne!(
            original,
            generate_etag(
                9,
                std::time::UNIX_EPOCH + std::time::Duration::from_nanos(1)
            )
        );
    }

    #[test]
    fn format_size_bytes() {
        assert_eq!(format_size(0), "0");
        assert_eq!(format_size(100), "100");
        assert_eq!(format_size(1023), "1023");
    }

    #[test]
    fn format_size_kb() {
        assert_eq!(format_size(1024), "1.0K");
        assert_eq!(format_size(2048), "2.0K");
        assert_eq!(format_size(1536), "1.5K");
    }

    #[test]
    fn format_size_mb() {
        assert_eq!(format_size(1024 * 1024), "1.0M");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0M");
    }

    #[test]
    fn format_size_gb() {
        assert_eq!(format_size(1024 * 1024 * 1024), "1.0G");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0G");
    }

    #[test]
    fn escape_html_special_chars() {
        assert_eq!(escape_html("<script>"), "&lt;script&gt;");
        assert_eq!(escape_html("a & b"), "a &amp; b");
        assert_eq!(escape_html("\"quoted\""), "&quot;quoted&quot;");
    }

    #[test]
    fn parent_path_normal() {
        assert_eq!(parent_path("/static/css/"), "/static/");
        assert_eq!(parent_path("/static/"), "/");
        assert_eq!(parent_path("/"), "/");
    }

    #[test]
    fn config_builder() {
        let config = StaticFilesConfig::new("./public")
            .prefix("/static")
            .show_hidden(false)
            .directory_listing(true);

        assert_eq!(config.directory, PathBuf::from("./public"));
        assert_eq!(config.prefix, "/static");
        assert!(!config.show_hidden);
        assert!(config.directory_listing);
    }

    #[test]
    fn static_files_builder() {
        let handler = StaticFiles::new("./assets")
            .prefix("/assets")
            .index_file("index.htm")
            .enable_directory_listing();

        assert_eq!(handler.config.prefix, "/assets");
        assert_eq!(handler.config.index_files, vec!["index.htm"]);
        assert!(handler.config.directory_listing);
    }

    #[test]
    fn leap_year_detection() {
        assert!(!is_leap_year(1900)); // Divisible by 100 but not 400
        assert!(is_leap_year(2000)); // Divisible by 400
        assert!(is_leap_year(2024)); // Divisible by 4 but not 100
        assert!(!is_leap_year(2023)); // Not divisible by 4
    }

    #[test]
    fn http_date_format() {
        let date = format_http_date(std::time::UNIX_EPOCH);
        assert_eq!(date, "Thu, 01 Jan 1970 00:00:00 GMT");
    }
}
