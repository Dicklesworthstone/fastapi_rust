//! Multipart form data parser.
//!
//! Provides parsing of `multipart/form-data` request bodies, commonly used for file uploads.
//! The parser enforces per-file and total size limits.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default maximum file size (10MB).
pub const DEFAULT_MAX_FILE_SIZE: usize = 10 * 1024 * 1024;

/// Default maximum total upload size (50MB).
pub const DEFAULT_MAX_TOTAL_SIZE: usize = 50 * 1024 * 1024;

/// Default maximum number of fields.
pub const DEFAULT_MAX_FIELDS: usize = 100;

/// Default threshold for spooling uploads to a temporary file (1MB).
pub const DEFAULT_SPOOL_THRESHOLD: usize = 1024 * 1024;
/// RFC 2046 recommends multipart boundary length <= 70 characters.
const MAX_BOUNDARY_LEN: usize = 70;
/// Maximum MIME delimiter line length, excluding the CRLF.
const MAX_DELIMITER_LINE_LEN: usize = 998;

/// Configuration for multipart parsing.
///
/// Register this with `App::builder().state(config)` to configure the
/// `MultipartForm` extractor. Request extensions can override the parser
/// settings, subject to the body limit in the request context.
#[derive(Debug, Clone)]
pub struct MultipartConfig {
    /// Maximum size per file in bytes.
    max_file_size: usize,
    /// Maximum total upload size in bytes.
    max_total_size: usize,
    /// Maximum number of fields (including files).
    max_fields: usize,
    /// Threshold above which uploaded files are spooled to a temporary file.
    spool_threshold: usize,
}

impl Default for MultipartConfig {
    fn default() -> Self {
        Self {
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            max_total_size: DEFAULT_MAX_TOTAL_SIZE,
            max_fields: DEFAULT_MAX_FIELDS,
            spool_threshold: DEFAULT_SPOOL_THRESHOLD,
        }
    }
}

impl MultipartConfig {
    /// Create a new configuration with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the maximum file size.
    #[must_use]
    pub fn max_file_size(mut self, size: usize) -> Self {
        self.max_file_size = size;
        self
    }

    /// Set the maximum total upload size.
    #[must_use]
    pub fn max_total_size(mut self, size: usize) -> Self {
        self.max_total_size = size;
        self
    }

    /// Set the maximum number of fields.
    #[must_use]
    pub fn max_fields(mut self, count: usize) -> Self {
        self.max_fields = count;
        self
    }

    /// Set the threshold above which files are spooled to a temporary file.
    #[must_use]
    pub fn spool_threshold(mut self, size: usize) -> Self {
        self.spool_threshold = size;
        self
    }

    /// Get the maximum file size.
    #[must_use]
    pub fn get_max_file_size(&self) -> usize {
        self.max_file_size
    }

    /// Get the maximum total upload size.
    #[must_use]
    pub fn get_max_total_size(&self) -> usize {
        self.max_total_size
    }

    /// Get the maximum number of fields.
    #[must_use]
    pub fn get_max_fields(&self) -> usize {
        self.max_fields
    }

    /// Get the spool-to-disk threshold.
    #[must_use]
    pub fn get_spool_threshold(&self) -> usize {
        self.spool_threshold
    }
}

/// Errors that can occur during multipart parsing.
#[derive(Debug)]
pub enum MultipartError {
    /// Missing boundary in Content-Type header.
    MissingBoundary,
    /// Invalid boundary format.
    InvalidBoundary,
    /// File size exceeds limit.
    FileTooLarge { size: usize, max: usize },
    /// Total upload size exceeds limit.
    TotalTooLarge { size: usize, max: usize },
    /// Too many fields.
    TooManyFields { count: usize, max: usize },
    /// Missing Content-Disposition header.
    MissingContentDisposition,
    /// Invalid Content-Disposition header.
    InvalidContentDisposition { detail: String },
    /// Invalid part headers.
    InvalidPartHeaders { detail: String },
    /// Unexpected end of input.
    UnexpectedEof,
    /// Invalid multipart format.
    InvalidFormat { detail: &'static str },
    /// I/O error while spooling streamed part data.
    Io { detail: String },
}

impl std::fmt::Display for MultipartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBoundary => write!(f, "missing boundary in multipart Content-Type"),
            Self::InvalidBoundary => write!(f, "invalid multipart boundary"),
            Self::FileTooLarge { size, max } => {
                write!(f, "file too large: {size} bytes exceeds limit of {max}")
            }
            Self::TotalTooLarge { size, max } => {
                write!(
                    f,
                    "total upload too large: {size} bytes exceeds limit of {max}"
                )
            }
            Self::TooManyFields { count, max } => {
                write!(f, "too many fields: {count} exceeds limit of {max}")
            }
            Self::MissingContentDisposition => {
                write!(f, "missing Content-Disposition header in part")
            }
            Self::InvalidContentDisposition { detail } => {
                write!(f, "invalid Content-Disposition: {detail}")
            }
            Self::InvalidPartHeaders { detail } => write!(f, "invalid part headers: {detail}"),
            Self::UnexpectedEof => write!(f, "unexpected end of multipart data"),
            Self::InvalidFormat { detail } => write!(f, "invalid multipart format: {detail}"),
            Self::Io { detail } => write!(f, "multipart I/O error: {detail}"),
        }
    }
}

impl std::error::Error for MultipartError {}

/// A parsed multipart form part.
#[derive(Debug, Clone)]
pub struct Part {
    /// Field name from Content-Disposition.
    pub name: String,
    /// Filename from Content-Disposition (if present).
    pub filename: Option<String>,
    /// Content-Type of the part (if present).
    pub content_type: Option<String>,
    /// The part's content.
    pub data: Vec<u8>,
    /// Additional headers.
    pub headers: HashMap<String, String>,
    spooled_path: Option<Arc<SpoolFile>>,
    spooled_len: Option<usize>,
}

impl Part {
    /// Returns true if this part is a file upload.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.filename.is_some()
    }

    /// Returns true if this part is a regular form field.
    #[must_use]
    pub fn is_field(&self) -> bool {
        self.filename.is_none()
    }

    /// Get the content as a UTF-8 string (for form fields).
    ///
    /// Returns `None` if the content is not valid UTF-8.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        std::str::from_utf8(&self.data).ok()
    }

    /// Get the size of the data in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.spooled_len.unwrap_or(self.data.len())
    }

    /// Returns true when this part's data is backed by a spooled temp file.
    #[must_use]
    pub fn is_spooled(&self) -> bool {
        self.spooled_path.is_some()
    }

    /// Path to the spooled temporary file, if this part is backed by disk.
    #[must_use]
    pub fn spooled_path(&self) -> Option<&Path> {
        self.spooled_path.as_ref().map(|file| file.0.as_path())
    }

    /// Read part bytes regardless of in-memory or spooled backing.
    pub fn bytes(&self) -> std::io::Result<Vec<u8>> {
        if let Some(path) = &self.spooled_path {
            std::fs::read(&path.0)
        } else {
            Ok(self.data.clone())
        }
    }
}

#[derive(Debug)]
enum UploadStorage {
    InMemory(Vec<u8>),
    SpooledTempFile { path: PathBuf, len: u64 },
}

/// An uploaded file with metadata and FastAPI-style async file operations.
#[derive(Debug)]
pub struct UploadFile {
    /// The field name.
    pub field_name: String,
    /// The original filename.
    pub filename: String,
    /// Content-Type of the file.
    pub content_type: String,
    storage: UploadStorage,
    spool_threshold: usize,
    cursor: u64,
    closed: bool,
}

impl UploadFile {
    /// Create a new UploadFile from a Part.
    ///
    /// Returns `None` if the part is not a file.
    #[must_use]
    pub fn from_part(part: Part) -> Option<Self> {
        Self::from_part_with_spool_threshold(part, DEFAULT_SPOOL_THRESHOLD)
    }

    /// Create a new UploadFile from a Part with a custom spool threshold.
    ///
    /// Returns `None` if the part is not a file.
    #[must_use]
    pub fn from_part_with_spool_threshold(part: Part, spool_threshold: usize) -> Option<Self> {
        let Part {
            name,
            filename,
            content_type,
            data,
            headers: _,
            spooled_path,
            spooled_len,
        } = part;
        let filename = filename?;

        let storage = if let Some(path) = spooled_path {
            UploadStorage::SpooledTempFile {
                path: SpoolFile::into_upload_path(path).ok()?,
                len: u64::try_from(spooled_len.unwrap_or(data.len())).unwrap_or(u64::MAX),
            }
        } else if data.len() > spool_threshold {
            match spool_to_tempfile(&data) {
                Ok(path) => UploadStorage::SpooledTempFile {
                    path,
                    len: u64::try_from(data.len()).unwrap_or(u64::MAX),
                },
                Err(_) => UploadStorage::InMemory(data),
            }
        } else {
            UploadStorage::InMemory(data)
        };

        Some(Self {
            field_name: name,
            filename,
            content_type: content_type.unwrap_or_else(|| "application/octet-stream".to_string()),
            storage,
            spool_threshold,
            cursor: 0,
            closed: false,
        })
    }

    /// Get the file size in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        match &self.storage {
            UploadStorage::InMemory(data) => data.len(),
            UploadStorage::SpooledTempFile { len, .. } => {
                usize::try_from(*len).unwrap_or(usize::MAX)
            }
        }
    }

    /// Returns true when this file has been spooled to a temporary file.
    #[must_use]
    pub fn is_spooled(&self) -> bool {
        matches!(self.storage, UploadStorage::SpooledTempFile { .. })
    }

    /// Path to the spooled temporary file, if this upload is backed by disk.
    #[must_use]
    pub fn spooled_path(&self) -> Option<&Path> {
        match &self.storage {
            UploadStorage::InMemory(_) => None,
            UploadStorage::SpooledTempFile { path, .. } => Some(path.as_path()),
        }
    }

    /// Read file contents without changing the current cursor.
    pub fn bytes(&self) -> std::io::Result<Vec<u8>> {
        match &self.storage {
            UploadStorage::InMemory(data) => Ok(data.clone()),
            UploadStorage::SpooledTempFile { path, .. } => std::fs::read(path),
        }
    }

    /// Consume the complete upload, moving an in-memory buffer or reading the
    /// recorded number of bytes from the spool file. The cursor is ignored.
    pub fn into_bytes(mut self) -> std::io::Result<Vec<u8>> {
        self.ensure_open()?;
        match &mut self.storage {
            UploadStorage::InMemory(bytes) => Ok(std::mem::take(bytes)),
            UploadStorage::SpooledTempFile { path, len } => {
                let mut bytes = Vec::new();
                let mut file = std::fs::File::open(path)?.take(*len);
                file.read_to_end(&mut bytes)?;
                if file.limit() != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "upload spool ended before its recorded size",
                    ));
                }
                Ok(bytes)
            }
        }
    }

    /// Read from the current cursor position.
    ///
    /// - `size = Some(n)`: read up to `n` bytes
    /// - `size = None`: read until EOF
    pub async fn read(&mut self, size: Option<usize>) -> std::io::Result<Vec<u8>> {
        self.ensure_open()?;

        match &mut self.storage {
            UploadStorage::InMemory(data) => {
                let start = usize::try_from(self.cursor).unwrap_or(usize::MAX);
                if start >= data.len() {
                    return Ok(Vec::new());
                }

                let end = match size {
                    Some(n) => start.saturating_add(n).min(data.len()),
                    None => data.len(),
                };
                self.cursor = u64::try_from(end).unwrap_or(u64::MAX);
                Ok(data[start..end].to_vec())
            }
            UploadStorage::SpooledTempFile { path, len } => {
                let mut file = std::fs::File::open(path)?;
                file.seek(SeekFrom::Start(self.cursor))?;

                let max_to_read = match size {
                    Some(n) => u64::try_from(n).unwrap_or(u64::MAX),
                    None => len.saturating_sub(self.cursor),
                };

                let mut reader = file.take(max_to_read);
                let mut out = Vec::new();
                reader.read_to_end(&mut out)?;
                self.cursor = self
                    .cursor
                    .saturating_add(u64::try_from(out.len()).unwrap_or(u64::MAX));
                Ok(out)
            }
        }
    }

    /// Write bytes at the current cursor position.
    ///
    /// Writes that extend past the configured spool threshold move the upload to disk.
    /// A seek past EOF followed by a write leaves a zero-filled gap.
    /// Returns the number of bytes written.
    pub async fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.ensure_open()?;
        if bytes.is_empty() {
            return Ok(0);
        }

        let end = self.cursor.checked_add(bytes.len() as u64).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "upload write exceeds file offset range",
            )
        })?;

        match &mut self.storage {
            UploadStorage::InMemory(data) if end > self.spool_threshold as u64 => {
                // Keep the memory buffer and cursor intact until the entire rollover succeeds.
                let (path, mut file) = create_spool_tempfile()?;
                file.write_all(data)?;
                file.seek(SeekFrom::Start(self.cursor))?;
                file.write_all(bytes)?;
                let len = end.max(data.len() as u64);
                self.storage = UploadStorage::SpooledTempFile {
                    path: path.into_path(),
                    len,
                };
            }
            UploadStorage::InMemory(data) => {
                // The threshold is a usize, so this branch's offsets fit in memory.
                let end = usize::try_from(end).expect("end is within spool threshold");
                if end > data.len() {
                    data.try_reserve(end - data.len())
                        .map_err(std::io::Error::other)?;
                    data.resize(end, 0);
                }
                data[end - bytes.len()..end].copy_from_slice(bytes);
            }
            UploadStorage::SpooledTempFile { path, len } => {
                let mut file = OpenOptions::new().write(true).open(path)?;
                file.seek(SeekFrom::Start(self.cursor))?;
                file.write_all(bytes)?;
                *len = (*len).max(end);
            }
        }
        self.cursor = end;
        Ok(bytes.len())
    }

    /// Move the current cursor.
    pub async fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.ensure_open()?;
        let new_cursor = resolve_seek(self.cursor, self.len_u64(), position)?;
        self.cursor = new_cursor;
        Ok(new_cursor)
    }

    /// Close the file handle and clean up any temporary storage.
    pub async fn close(&mut self) -> std::io::Result<()> {
        if self.closed {
            return Ok(());
        }

        if let UploadStorage::SpooledTempFile { path, .. } = &self.storage {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        self.closed = true;
        Ok(())
    }

    /// Get the file extension from the filename.
    #[must_use]
    pub fn extension(&self) -> Option<&str> {
        self.filename
            .rsplit('.')
            .next()
            .filter(|ext| !ext.is_empty() && *ext != self.filename)
    }

    fn ensure_open(&self) -> std::io::Result<()> {
        if self.closed {
            Err(std::io::Error::other("upload file is closed"))
        } else {
            Ok(())
        }
    }

    fn len_u64(&self) -> u64 {
        match &self.storage {
            UploadStorage::InMemory(data) => u64::try_from(data.len()).unwrap_or(u64::MAX),
            UploadStorage::SpooledTempFile { len, .. } => *len,
        }
    }
}

impl Drop for UploadFile {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if let UploadStorage::SpooledTempFile { path, .. } = &self.storage {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn resolve_seek(current: u64, len: u64, position: SeekFrom) -> std::io::Result<u64> {
    let next = match position {
        SeekFrom::Start(offset) => i128::from(offset),
        SeekFrom::End(offset) => i128::from(len) + i128::from(offset),
        SeekFrom::Current(offset) => i128::from(current) + i128::from(offset),
    };

    if next < 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "seek before start of file",
        ));
    }

    u64::try_from(next).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "seek target exceeds addressable range",
        )
    })
}

static UPLOAD_SPOOL_COUNTER: AtomicU64 = AtomicU64::new(1);

// Own the path from creation until a mutable UploadFile takes responsibility.
// Completed parser parts share ownership across clones and clean up on errors.
#[derive(Debug)]
struct SpoolFile(PathBuf);

impl SpoolFile {
    fn into_path(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }

    fn into_upload_path(file: Arc<Self>) -> std::io::Result<PathBuf> {
        match Arc::try_unwrap(file) {
            Ok(owned) => Ok(owned.into_path()),
            Err(shared) => {
                // The upload may be written or closed while another Part still
                // reads its original data. Copy directly between files.
                let mut source = std::fs::File::open(&shared.0)?;
                let (copy, mut destination) = create_spool_tempfile()?;
                std::io::copy(&mut source, &mut destination)?;
                Ok(copy.into_path())
            }
        }
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

fn create_spool_tempfile() -> std::io::Result<(SpoolFile, std::fs::File)> {
    let temp_dir = std::env::temp_dir();
    let ts_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    for _ in 0..32 {
        let counter = UPLOAD_SPOOL_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = temp_dir.join(format!(
            "fastapi-rust-upload-{}-{ts_nanos}-{counter}.tmp",
            std::process::id()
        ));

        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&candidate) {
            Ok(file) => return Ok((SpoolFile(candidate), file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique spool file",
    ))
}

fn spool_to_tempfile(data: &[u8]) -> std::io::Result<PathBuf> {
    let (path, mut file) = create_spool_tempfile()?;
    file.write_all(data)?;
    Ok(path.into_path())
}

/// Parse boundary from Content-Type header.
///
/// Content-Type format: `multipart/form-data; boundary=----WebKitFormBoundary...`
pub fn parse_boundary(content_type: &str) -> Result<String, MultipartError> {
    let content_type = content_type.trim();
    let main = content_type.split(';').next().unwrap_or("").trim();
    if !main.eq_ignore_ascii_case("multipart/form-data") {
        return Err(MultipartError::InvalidBoundary);
    }

    for part in content_type.split(';').skip(1) {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("boundary") {
            let boundary = v.trim();
            let boundary = boundary.trim_matches('"').trim_matches('\'');
            if boundary.is_empty() || boundary.len() > MAX_BOUNDARY_LEN {
                return Err(MultipartError::InvalidBoundary);
            }
            return Ok(boundary.to_string());
        }
    }

    Err(MultipartError::MissingBoundary)
}

/// Multipart parser (boundary-based).
#[derive(Debug)]
pub struct MultipartParser {
    boundary: Vec<u8>,
    config: MultipartConfig,
}

/// Incremental parser state for streamed multipart bodies.
#[derive(Debug, Default)]
pub struct MultipartStreamState {
    started: bool,
    discarded_preamble: bool,
    done: bool,
    part_count: usize,
    total_size: usize,
    current_part: Option<StreamingPartState>,
}

/// Offsets relative to the unconsumed input. The CRLF introducing a delimiter
/// belongs to the delimiter, including when the preceding part is empty.
#[derive(Debug)]
struct Delimiter {
    start: usize,
    end: usize,
    closing: bool,
}

enum DelimiterSearch {
    Found(Delimiter),
    /// All bytes before this offset can be emitted or discarded immediately.
    NeedMore(usize),
}

#[derive(Debug)]
enum PartStreamingStorage {
    InMemory(Vec<u8>),
    SpooledTempFile { path: SpoolFile, len: usize },
}

#[derive(Debug)]
struct StreamingPartState {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    headers: HashMap<String, String>,
    size: usize,
    storage: PartStreamingStorage,
}

impl StreamingPartState {
    fn new(
        name: String,
        filename: Option<String>,
        content_type: Option<String>,
        headers: HashMap<String, String>,
    ) -> Self {
        Self {
            name,
            filename,
            content_type,
            headers,
            size: 0,
            storage: PartStreamingStorage::InMemory(Vec::new()),
        }
    }

    fn append(
        &mut self,
        chunk: &[u8],
        config: &MultipartConfig,
        total_size: &mut usize,
    ) -> Result<(), MultipartError> {
        if chunk.is_empty() {
            return Ok(());
        }

        let next_size = self.size.saturating_add(chunk.len());
        if self.filename.is_some() && next_size > config.max_file_size {
            return Err(MultipartError::FileTooLarge {
                size: next_size,
                max: config.max_file_size,
            });
        }

        let next_total = total_size.saturating_add(chunk.len());
        if next_total > config.max_total_size {
            return Err(MultipartError::TotalTooLarge {
                size: next_total,
                max: config.max_total_size,
            });
        }

        match &mut self.storage {
            PartStreamingStorage::InMemory(data) => {
                if self.filename.is_some() && next_size > config.spool_threshold {
                    let (path, mut file) =
                        create_spool_tempfile().map_err(|e| MultipartError::Io {
                            detail: format!("failed to create spool tempfile: {e}"),
                        })?;
                    file.write_all(data).map_err(|e| MultipartError::Io {
                        detail: format!("failed to write spool tempfile: {e}"),
                    })?;
                    file.write_all(chunk).map_err(|e| MultipartError::Io {
                        detail: format!("failed to write spool tempfile: {e}"),
                    })?;
                    self.storage = PartStreamingStorage::SpooledTempFile {
                        path,
                        len: next_size,
                    };
                } else {
                    data.extend_from_slice(chunk);
                }
            }
            PartStreamingStorage::SpooledTempFile { path, len } => {
                let mut file = OpenOptions::new().append(true).open(&path.0).map_err(|e| {
                    MultipartError::Io {
                        detail: format!("failed to open spool tempfile for append: {e}"),
                    }
                })?;
                file.write_all(chunk).map_err(|e| MultipartError::Io {
                    detail: format!("failed to append spool tempfile: {e}"),
                })?;
                *len = next_size;
            }
        }

        self.size = next_size;
        *total_size = next_total;
        Ok(())
    }

    fn into_part(self) -> Part {
        let (data, spooled_path, spooled_len) = match self.storage {
            PartStreamingStorage::InMemory(data) => {
                let len = data.len();
                (data, None, Some(len))
            }
            PartStreamingStorage::SpooledTempFile { path, len } => {
                (Vec::new(), Some(Arc::new(path)), Some(len))
            }
        };

        Part {
            name: self.name,
            filename: self.filename,
            content_type: self.content_type,
            data,
            headers: self.headers,
            spooled_path,
            spooled_len,
        }
    }
}

impl MultipartStreamState {
    /// Returns true if the closing boundary has been fully parsed.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.done
    }
}

impl MultipartParser {
    /// Create a new parser with the given boundary.
    #[must_use]
    pub fn new(boundary: &str, config: MultipartConfig) -> Self {
        Self {
            boundary: format!("--{boundary}").into_bytes(),
            config,
        }
    }

    /// Parse all parts from the body.
    pub fn parse(&self, body: &[u8]) -> Result<Vec<Part>, MultipartError> {
        let mut parts = Vec::new();
        let mut total_size = 0usize;
        let DelimiterSearch::Found(mut delimiter) = self.find_delimiter(body, true, true) else {
            return Err(MultipartError::UnexpectedEof);
        };
        let mut remaining = body;

        while !delimiter.closing {
            if parts.len() >= self.config.max_fields {
                return Err(MultipartError::TooManyFields {
                    count: parts.len() + 1,
                    max: self.config.max_fields,
                });
            }
            let (headers, data_start) = self.parse_part_headers(remaining, delimiter.end)?;
            let content_disp = headers
                .get("content-disposition")
                .ok_or(MultipartError::MissingContentDisposition)?;
            let (name, filename) = parse_content_disposition(content_disp)?;
            let content_type = headers.get("content-type").cloned();

            remaining = &remaining[data_start..];
            let DelimiterSearch::Found(next) = self.find_delimiter(remaining, false, true) else {
                return Err(MultipartError::UnexpectedEof);
            };
            let data = &remaining[..next.start];

            if filename.is_some() && data.len() > self.config.max_file_size {
                return Err(MultipartError::FileTooLarge {
                    size: data.len(),
                    max: self.config.max_file_size,
                });
            }

            total_size += data.len();
            if total_size > self.config.max_total_size {
                return Err(MultipartError::TotalTooLarge {
                    size: total_size,
                    max: self.config.max_total_size,
                });
            }

            parts.push(Part {
                name,
                filename,
                content_type,
                data: data.to_vec(),
                headers,
                spooled_path: None,
                spooled_len: None,
            });

            delimiter = next;
        }

        Ok(parts)
    }

    /// Parse any newly-available parts from a streamed multipart buffer.
    ///
    /// This method mutates `buffer` by draining bytes that were fully consumed.
    /// It can be called repeatedly as new bytes arrive.
    ///
    /// - Set `eof = false` while more chunks may still arrive.
    /// - Set `eof = true` on the final call to enforce that the stream ended on
    ///   a valid multipart boundary.
    pub fn parse_incremental(
        &self,
        buffer: &mut Vec<u8>,
        state: &mut MultipartStreamState,
        eof: bool,
    ) -> Result<Vec<Part>, MultipartError> {
        let mut parsed = Vec::new();

        loop {
            if state.done {
                buffer.clear(); // Discard any MIME epilogue.
                return Ok(parsed);
            }
            if state.started && state.current_part.is_none() {
                if state.part_count >= self.config.max_fields {
                    return Err(MultipartError::TooManyFields {
                        count: state.part_count + 1,
                        max: self.config.max_fields,
                    });
                }
                let (headers, data_start) = match self.parse_part_headers(buffer, 0) {
                    Ok(headers) => headers,
                    Err(MultipartError::UnexpectedEof) if !eof => return Ok(parsed),
                    Err(error) => return Err(error),
                };
                let content_disp = headers
                    .get("content-disposition")
                    .ok_or(MultipartError::MissingContentDisposition)?;
                let (name, filename) = parse_content_disposition(content_disp)?;
                let content_type = headers.get("content-type").cloned();
                state.current_part = Some(StreamingPartState::new(
                    name,
                    filename,
                    content_type,
                    headers,
                ));
                buffer.drain(..data_start);
            }

            let initial = !state.started && !state.discarded_preamble;
            match self.find_delimiter(buffer, initial, eof) {
                DelimiterSearch::Found(delimiter) => {
                    if let Some(mut part) = state.current_part.take() {
                        part.append(
                            &buffer[..delimiter.start],
                            &self.config,
                            &mut state.total_size,
                        )?;
                        parsed.push(part.into_part());
                        state.part_count += 1;
                    }
                    buffer.drain(..delimiter.end);
                    state.started = true;
                    state.done = delimiter.closing;
                }
                DelimiterSearch::NeedMore(_) if eof => return Err(MultipartError::UnexpectedEof),
                DelimiterSearch::NeedMore(safe) => {
                    if let Some(part) = &mut state.current_part {
                        part.append(&buffer[..safe], &self.config, &mut state.total_size)?;
                    } else if safe > 0 {
                        state.discarded_preamble = true;
                    }
                    buffer.drain(..safe);
                    return Ok(parsed);
                }
            }
        }
    }

    /// Find a complete delimiter line. A closing marker is ambiguous until the
    /// line ends or EOF is known: e.g. "--boundary--notes" can be file data.
    fn find_delimiter(&self, data: &[u8], initial: bool, eof: bool) -> DelimiterSearch {
        let marker = &self.boundary;
        for (i, candidate) in data.windows(marker.len()).enumerate() {
            if candidate != marker.as_slice() {
                continue;
            }
            let start = if i == 0 && initial {
                0
            } else if i >= 2 && &data[i - 2..i] == b"\r\n" {
                i - 2
            } else {
                continue;
            };
            let mut end = i + marker.len();
            let tail = &data[end..];
            if tail == b"-" && !eof {
                return DelimiterSearch::NeedMore(start);
            }
            let closing = tail.starts_with(b"--");
            if closing {
                end += 2;
            }
            // RFC 2046 permits transport padding on delimiter lines. Bound the
            // lookbehind even for a stream of spaces by the MIME line length.
            while end - i < MAX_DELIMITER_LINE_LEN && matches!(data.get(end), Some(b' ' | b'\t')) {
                end += 1;
            }
            let suffix = &data[end..];
            if suffix.starts_with(b"\r\n") {
                return DelimiterSearch::Found(Delimiter {
                    start,
                    end: end + 2,
                    closing,
                });
            }
            if eof && closing && suffix.is_empty() {
                return DelimiterSearch::Found(Delimiter {
                    start,
                    end,
                    closing,
                });
            }
            if !eof && (suffix.is_empty() || suffix == b"\r") {
                return DelimiterSearch::NeedMore(start);
            }
        }
        // A split delimiter may still contain the leading CRLF and a partial marker.
        DelimiterSearch::NeedMore(data.len().saturating_sub(marker.len() + 1))
    }

    fn parse_part_headers(
        &self,
        data: &[u8],
        start: usize,
    ) -> Result<(HashMap<String, String>, usize), MultipartError> {
        let mut headers = HashMap::new();
        let mut pos = start;

        loop {
            let line_end = find_crlf(data, pos)?;
            let line = &data[pos..line_end];
            if line.is_empty() {
                return Ok((headers, line_end + 2));
            }

            let line_str =
                std::str::from_utf8(line).map_err(|_| MultipartError::InvalidPartHeaders {
                    detail: "invalid UTF-8 in header".to_string(),
                })?;

            if let Some((name, value)) = line_str.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }

            pos = line_end + 2;
        }
    }
}

fn find_crlf(data: &[u8], start: usize) -> Result<usize, MultipartError> {
    if data.len() < 2 {
        return Err(MultipartError::UnexpectedEof);
    }
    let end = data.len() - 1;
    for i in start..end {
        if data[i..i + 2] == *b"\r\n" {
            return Ok(i);
        }
    }
    Err(MultipartError::UnexpectedEof)
}

/// Parse Content-Disposition header value.
///
/// Format: `form-data; name=\"field\"; filename=\"file.txt\"`
fn parse_content_disposition(value: &str) -> Result<(String, Option<String>), MultipartError> {
    let mut name = None;
    let mut filename = None;

    for part in value.split(';') {
        let part = part.trim();
        if part.eq_ignore_ascii_case("form-data") {
            continue;
        }

        if let Some((key, raw_value)) = part.split_once('=') {
            let key = key.trim();
            let value = raw_value.trim();
            if key.eq_ignore_ascii_case("name") {
                name = Some(unquote(value));
            } else if key.eq_ignore_ascii_case("filename") {
                let unquoted = unquote(value);
                if unquoted.contains("..")
                    || unquoted.contains('/')
                    || unquoted.contains('\\')
                    || unquoted.contains('\0')
                {
                    return Err(MultipartError::InvalidContentDisposition {
                        detail: "filename contains path traversal characters".to_string(),
                    });
                }
                filename = Some(unquoted);
            }
        }
    }

    let name = name.ok_or_else(|| MultipartError::InvalidContentDisposition {
        detail: "missing name parameter".to_string(),
    })?;

    Ok((name, filename))
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Failure to bind a named multipart file parameter.
#[derive(Debug, PartialEq, Eq)]
pub enum FileFieldError {
    /// The request contained no part with the required name.
    Missing(String),
    /// A selected part had no filename. Lists also report its index within the field.
    ExpectedFile { name: String, index: Option<usize> },
    /// The temporary file belonging to a parsed part could not be transferred.
    Storage,
}

/// Bind file parameters from a single parsed multipart body in a generated route.
#[doc(hidden)]
pub trait MultipartFileField: Sized {
    fn optional(form: &mut MultipartForm, name: &str) -> Result<Option<Self>, FileFieldError>;

    fn required(form: &mut MultipartForm, name: &str) -> Result<Self, FileFieldError> {
        Self::optional(form, name)?.ok_or_else(|| FileFieldError::Missing(name.to_owned()))
    }
}

fn uploaded_part(
    part: Part,
    spool_threshold: usize,
    index: Option<usize>,
) -> Result<UploadFile, FileFieldError> {
    if !part.is_file() {
        return Err(FileFieldError::ExpectedFile {
            name: part.name,
            index,
        });
    }
    UploadFile::from_part_with_spool_threshold(part, spool_threshold).ok_or(FileFieldError::Storage)
}

impl MultipartFileField for UploadFile {
    fn optional(form: &mut MultipartForm, name: &str) -> Result<Option<Self>, FileFieldError> {
        let threshold = form.spool_threshold;
        // HTML form scalar selection uses the last value for a repeated name.
        form.take_named_parts(name)
            .last()
            .map(|part| uploaded_part(part, threshold, None))
            .transpose()
    }
}

impl MultipartFileField for Vec<UploadFile> {
    fn optional(form: &mut MultipartForm, name: &str) -> Result<Option<Self>, FileFieldError> {
        let threshold = form.spool_threshold;
        let files = form
            .take_named_parts(name)
            .enumerate()
            .map(|(index, part)| uploaded_part(part, threshold, Some(index)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((!files.is_empty()).then_some(files))
    }
}

impl MultipartFileField for Vec<u8> {
    fn optional(form: &mut MultipartForm, name: &str) -> Result<Option<Self>, FileFieldError> {
        UploadFile::optional(form, name)?
            .map(UploadFile::into_bytes)
            .transpose()
            .map_err(|_| FileFieldError::Storage)
    }
}

impl MultipartFileField for Vec<Vec<u8>> {
    fn optional(form: &mut MultipartForm, name: &str) -> Result<Option<Self>, FileFieldError> {
        Vec::<UploadFile>::optional(form, name)?
            .map(|files| files.into_iter().map(UploadFile::into_bytes).collect())
            .transpose()
            .map_err(|_: std::io::Error| FileFieldError::Storage)
    }
}

/// Parsed multipart form data.
#[derive(Debug)]
pub struct MultipartForm {
    parts: Vec<Part>,
    spool_threshold: usize,
}

impl Default for MultipartForm {
    fn default() -> Self {
        Self::new()
    }
}

impl MultipartForm {
    /// Create a new empty form.
    #[must_use]
    pub fn new() -> Self {
        Self {
            parts: Vec::new(),
            spool_threshold: DEFAULT_SPOOL_THRESHOLD,
        }
    }

    /// Create from parsed parts.
    #[must_use]
    pub fn from_parts(parts: Vec<Part>) -> Self {
        Self {
            parts,
            spool_threshold: DEFAULT_SPOOL_THRESHOLD,
        }
    }

    /// Create from parsed parts with a custom file spool threshold.
    #[must_use]
    pub fn from_parts_with_spool_threshold(parts: Vec<Part>, spool_threshold: usize) -> Self {
        Self {
            parts,
            spool_threshold,
        }
    }

    fn take_named_parts<'a>(&'a mut self, name: &'a str) -> impl Iterator<Item = Part> + 'a {
        self.parts.extract_if(.., move |part| part.name == name)
    }

    /// Get all parts.
    #[must_use]
    pub fn parts(&self) -> &[Part] {
        &self.parts
    }

    /// Consume the form and return all parsed parts.
    #[must_use]
    pub fn into_parts(self) -> Vec<Part> {
        self.parts
    }

    /// Get a form field value by name.
    #[must_use]
    pub fn get_field(&self, name: &str) -> Option<&str> {
        self.parts
            .iter()
            .find(|p| p.name == name && p.filename.is_none())
            .and_then(|p| p.text())
    }

    /// Get a file by field name.
    #[must_use]
    pub fn get_file(&self, name: &str) -> Option<UploadFile> {
        self.parts
            .iter()
            .find(|p| p.name == name && p.filename.is_some())
            .and_then(|part| Self::upload_from_borrowed_part(part, self.spool_threshold))
    }

    /// Remove and return a file by field name without cloning part data.
    pub fn take_file(&mut self, name: &str) -> Option<UploadFile> {
        let index = self
            .parts
            .iter()
            .position(|p| p.name == name && p.filename.is_some())?;
        let part = self.parts.swap_remove(index);
        UploadFile::from_part_with_spool_threshold(part, self.spool_threshold)
    }

    /// Get all files.
    #[must_use]
    pub fn files(&self) -> Vec<UploadFile> {
        self.parts
            .iter()
            .filter(|p| p.filename.is_some())
            .filter_map(|part| Self::upload_from_borrowed_part(part, self.spool_threshold))
            .collect()
    }

    /// Consume the form and return all file uploads without cloning part data.
    #[must_use]
    pub fn into_files(self) -> Vec<UploadFile> {
        let spool_threshold = self.spool_threshold;
        self.parts
            .into_iter()
            .filter_map(|part| UploadFile::from_part_with_spool_threshold(part, spool_threshold))
            .collect()
    }

    /// Get all regular form fields as (name, value) pairs.
    #[must_use]
    pub fn fields(&self) -> Vec<(&str, &str)> {
        self.parts
            .iter()
            .filter(|p| p.filename.is_none())
            .filter_map(|p| Some((p.name.as_str(), p.text()?)))
            .collect()
    }

    /// Get all values for a field name (for multiple file uploads).
    #[must_use]
    pub fn get_files(&self, name: &str) -> Vec<UploadFile> {
        self.parts
            .iter()
            .filter(|p| p.name == name && p.filename.is_some())
            .filter_map(|part| Self::upload_from_borrowed_part(part, self.spool_threshold))
            .collect()
    }

    /// Check if a field exists.
    #[must_use]
    pub fn has_field(&self, name: &str) -> bool {
        self.parts.iter().any(|p| p.name == name)
    }

    /// Get the number of parts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.parts.len()
    }

    /// Check if the form is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    fn upload_from_borrowed_part(part: &Part, spool_threshold: usize) -> Option<UploadFile> {
        UploadFile::from_part_with_spool_threshold(part.clone(), spool_threshold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consuming_a_spooled_upload_checks_its_length_and_removes_the_file() {
        let body = b"--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a\"\r\n\r\n1234\r\n--b--\r\n";
        let parts = MultipartParser::new("b", MultipartConfig::default()).parse(body).unwrap();
        let file = UploadFile::from_part_with_spool_threshold(parts.into_iter().next().unwrap(), 1).unwrap();
        let path = file.spooled_path().unwrap().to_owned();
        std::fs::write(&path, b"x").unwrap();
        assert_eq!(file.into_bytes().unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        assert!(!path.exists());
    }

    #[test]
    fn test_parse_boundary() {
        let ct = "multipart/form-data; boundary=----WebKitFormBoundary7MA4YWxkTrZu0gW";
        let boundary = parse_boundary(ct).unwrap();
        assert_eq!(boundary, "----WebKitFormBoundary7MA4YWxkTrZu0gW");
    }

    #[test]
    fn test_parse_boundary_quoted() {
        let ct = r#"multipart/form-data; boundary="simple-boundary""#;
        let boundary = parse_boundary(ct).unwrap();
        assert_eq!(boundary, "simple-boundary");
    }

    #[test]
    fn test_parse_boundary_case_insensitive_param_name() {
        let ct = r#"multipart/form-data; Boundary="simple-boundary""#;
        let boundary = parse_boundary(ct).unwrap();
        assert_eq!(boundary, "simple-boundary");
    }

    #[test]
    fn test_parse_boundary_missing() {
        let ct = "multipart/form-data";
        let result = parse_boundary(ct);
        assert!(matches!(result, Err(MultipartError::MissingBoundary)));
    }

    #[test]
    fn test_parse_boundary_rejects_too_long_value() {
        let too_long = "a".repeat(MAX_BOUNDARY_LEN + 1);
        let ct = format!("multipart/form-data; boundary={too_long}");
        let result = parse_boundary(&ct);
        assert!(matches!(result, Err(MultipartError::InvalidBoundary)));
    }

    #[test]
    fn test_parse_boundary_wrong_content_type() {
        let ct = "application/json";
        let result = parse_boundary(ct);
        assert!(matches!(result, Err(MultipartError::InvalidBoundary)));
    }

    #[test]
    fn test_parse_content_disposition_case_insensitive_params() {
        let (name, filename) =
            parse_content_disposition("form-data; Name=\"field\"; FileName=\"upload.txt\"")
                .expect("content disposition should parse");
        assert_eq!(name, "field");
        assert_eq!(filename.as_deref(), Some("upload.txt"));
    }

    #[test]
    fn test_parse_simple_form() {
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"field1\"\r\n",
            "\r\n",
            "value1\r\n",
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"field2\"\r\n",
            "\r\n",
            "value2\r\n",
            "------boundary--\r\n"
        );

        let parser = MultipartParser::new(boundary, MultipartConfig::default());
        let parts = parser.parse(body.as_bytes()).unwrap();

        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name, "field1");
        assert_eq!(parts[0].text(), Some("value1"));
        assert!(parts[0].is_field());

        assert_eq!(parts[1].name, "field2");
        assert_eq!(parts[1].text(), Some("value2"));
    }

    #[test]
    fn test_parse_simple_form_with_mixed_case_disposition_params() {
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; Name=\"field1\"\r\n",
            "\r\n",
            "value1\r\n",
            "------boundary\r\n",
            "Content-Disposition: form-data; Name=\"file\"; FileName=\"note.txt\"\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hello\r\n",
            "------boundary--\r\n"
        );

        let parser = MultipartParser::new(boundary, MultipartConfig::default());
        let parts = parser.parse(body.as_bytes()).expect("multipart parse");

        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name, "field1");
        assert_eq!(parts[0].text(), Some("value1"));
        assert_eq!(parts[1].name, "file");
        assert_eq!(parts[1].filename.as_deref(), Some("note.txt"));
        assert_eq!(parts[1].text(), Some("hello"));
    }

    #[test]
    fn test_parse_file_upload() {
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "Hello, World!\r\n",
            "------boundary--\r\n"
        );

        let parser = MultipartParser::new(boundary, MultipartConfig::default());
        let parts = parser.parse(body.as_bytes()).unwrap();

        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].name, "file");
        assert_eq!(parts[0].filename, Some("test.txt".to_string()));
        assert_eq!(parts[0].content_type, Some("text/plain".to_string()));
        assert_eq!(parts[0].text(), Some("Hello, World!"));
        assert!(parts[0].is_file());
    }

    #[test]
    fn test_parse_mixed_form() {
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"description\"\r\n",
            "\r\n",
            "A test file\r\n",
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"data.bin\"\r\n",
            "Content-Type: application/octet-stream\r\n",
            "\r\n",
            "\x00\x01\x02\x03\r\n",
            "------boundary--\r\n"
        );

        let parser = MultipartParser::new(boundary, MultipartConfig::default());
        let parts = parser.parse(body.as_bytes()).unwrap();

        assert_eq!(parts.len(), 2);

        assert_eq!(parts[0].name, "description");
        assert!(parts[0].is_field());
        assert_eq!(parts[0].text(), Some("A test file"));

        assert_eq!(parts[1].name, "file");
        assert!(parts[1].is_file());
        assert_eq!(parts[1].data, vec![0x00, 0x01, 0x02, 0x03]);
    }

    #[test]
    fn test_multipart_form_helpers() {
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"name\"\r\n",
            "\r\n",
            "John\r\n",
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"avatar\"; filename=\"photo.jpg\"\r\n",
            "Content-Type: image/jpeg\r\n",
            "\r\n",
            "JPEG DATA\r\n",
            "------boundary--\r\n"
        );

        let parser = MultipartParser::new(boundary, MultipartConfig::default());
        let parts = parser.parse(body.as_bytes()).unwrap();
        let form = MultipartForm::from_parts(parts);

        assert_eq!(form.get_field("name"), Some("John"));
        assert!(form.has_field("avatar"));
        assert_eq!(form.files().len(), 1);
        let f = form.get_file("avatar").unwrap();
        assert_eq!(f.filename, "photo.jpg");
        assert_eq!(f.content_type, "image/jpeg");
    }

    #[test]
    fn test_multipart_form_take_file_and_into_files_move_data() {
        let parts = vec![
            Part {
                name: "note".to_string(),
                filename: None,
                content_type: None,
                data: b"hi".to_vec(),
                headers: HashMap::new(),
                spooled_path: None,
                spooled_len: None,
            },
            Part {
                name: "avatar".to_string(),
                filename: Some("a.bin".to_string()),
                content_type: Some("application/octet-stream".to_string()),
                data: vec![1, 2, 3, 4],
                headers: HashMap::new(),
                spooled_path: None,
                spooled_len: None,
            },
            Part {
                name: "avatar".to_string(),
                filename: Some("b.bin".to_string()),
                content_type: Some("application/octet-stream".to_string()),
                data: vec![9; 32],
                headers: HashMap::new(),
                spooled_path: None,
                spooled_len: None,
            },
        ];

        let mut form = MultipartForm::from_parts_with_spool_threshold(parts, 8);
        let first = form.take_file("avatar").expect("first avatar file");
        assert_eq!(first.filename, "a.bin");
        assert_eq!(form.get_field("note"), Some("hi"));
        assert_eq!(form.get_files("avatar").len(), 1);

        let files = form.into_files();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "b.bin");
        assert!(
            files[0].is_spooled(),
            "remaining file should respect custom spool threshold"
        );
    }

    #[test]
    fn test_multipart_form_respects_custom_spool_threshold() {
        let part = Part {
            name: "avatar".to_string(),
            filename: Some("photo.jpg".to_string()),
            content_type: Some("image/jpeg".to_string()),
            data: vec![0xAB; 64],
            headers: HashMap::new(),
            spooled_path: None,
            spooled_len: None,
        };

        let form = MultipartForm::from_parts_with_spool_threshold(vec![part], 1);
        let mut file = form.get_file("avatar").expect("avatar file");
        assert!(file.is_spooled(), "custom threshold should force spooling");

        let spooled_path = file
            .spooled_path()
            .expect("spooled file path")
            .to_path_buf();
        assert!(spooled_path.exists(), "spooled file should exist");

        futures_executor::block_on(file.close()).expect("close upload");
        assert!(!spooled_path.exists(), "spooled file should be removed");
    }

    #[test]
    fn test_boundary_like_sequence_in_part_body_does_not_terminate_part() {
        // Ensure we do not treat an in-body "------boundaryX" as a boundary delimiter.
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"data.bin\"\r\n",
            "Content-Type: application/octet-stream\r\n",
            "\r\n",
            "line1\r\n",
            "------boundaryX\r\n",
            "line2\r\n",
            "------boundary--\r\n"
        );

        let parser = MultipartParser::new(boundary, MultipartConfig::default());
        let parts = parser.parse(body.as_bytes()).unwrap();

        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].name, "file");
        assert!(parts[0].is_file());
        assert_eq!(parts[0].data, b"line1\r\n------boundaryX\r\nline2".to_vec());
    }

    #[test]
    fn test_upload_file_async_read_seek_write() {
        let part = Part {
            name: "file".to_string(),
            filename: Some("note.txt".to_string()),
            content_type: Some("text/plain".to_string()),
            data: b"hello".to_vec(),
            headers: HashMap::new(),
            spooled_path: None,
            spooled_len: None,
        };

        let mut file = UploadFile::from_part(part).expect("expected file");
        assert!(!file.is_spooled());

        let first = futures_executor::block_on(file.read(Some(2))).expect("read prefix");
        assert_eq!(first, b"he".to_vec());

        futures_executor::block_on(file.seek(SeekFrom::Start(0))).expect("seek start");
        futures_executor::block_on(file.write(b"Y")).expect("overwrite first byte");
        futures_executor::block_on(file.seek(SeekFrom::Start(0))).expect("seek start");
        let all = futures_executor::block_on(file.read(None)).expect("read full file");
        assert_eq!(all, b"Yello".to_vec());

        futures_executor::block_on(file.close()).expect("close upload");
        assert!(futures_executor::block_on(file.read(Some(1))).is_err());
    }

    #[test]
    fn test_upload_file_spools_large_payload() {
        let payload_len = DEFAULT_SPOOL_THRESHOLD + 4096;
        let payload = vec![b'a'; payload_len];
        let part = Part {
            name: "file".to_string(),
            filename: Some("large.bin".to_string()),
            content_type: Some("application/octet-stream".to_string()),
            data: payload.clone(),
            headers: HashMap::new(),
            spooled_path: None,
            spooled_len: None,
        };

        let mut file = UploadFile::from_part(part).expect("expected file");
        assert!(file.is_spooled());
        assert_eq!(file.size(), payload_len);

        let spooled_path = file
            .spooled_path()
            .expect("spooled file path")
            .to_path_buf();
        assert!(spooled_path.exists());

        let full = file.bytes().expect("read full bytes");
        assert_eq!(full.len(), payload_len);
        assert_eq!(full, payload);

        let prefix = futures_executor::block_on(file.read(Some(8))).expect("read prefix");
        assert_eq!(prefix, b"aaaaaaaa".to_vec());

        futures_executor::block_on(file.close()).expect("close upload");
        assert!(!spooled_path.exists());
    }

    #[test]
    fn writes_roll_over_at_the_configured_threshold_and_preserve_file_semantics() {
        let body = b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note\"\r\n\r\nabc\r\n--b--\r\n";
        let parser = MultipartParser::new("b", MultipartConfig::default());
        let part = parser.parse(body).unwrap().pop().unwrap();
        let mut file = UploadFile::from_part_with_spool_threshold(part, 4).unwrap();
        futures_executor::block_on(async {
            file.seek(SeekFrom::End(0)).await.unwrap();
            file.write(b"d").await.unwrap();
            assert!(!file.is_spooled());
            file.seek(SeekFrom::Start(2)).await.unwrap();
            file.write(b"XYZ").await.unwrap();
            assert!(file.is_spooled());
            assert_eq!(file.size(), 5);
            assert_eq!(file.bytes().unwrap(), b"abXYZ");
            assert_eq!(file.seek(SeekFrom::Current(0)).await.unwrap(), 5);

            file.seek(SeekFrom::Start(9)).await.unwrap();
            file.write(b"!").await.unwrap();
            assert_eq!(file.bytes().unwrap(), b"abXYZ\0\0\0\0!");
            let path = file.spooled_path().unwrap().to_owned();
            file.close().await.unwrap();
            assert!(!path.exists());
        });
    }

    #[test]
    fn sparse_write_rolls_over_without_allocating_the_gap_in_memory() {
        let body = b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note\"\r\n\r\na\r\n--b--\r\n";
        let parser = MultipartParser::new("b", MultipartConfig::default());
        let part = parser.parse(body).unwrap().pop().unwrap();
        let mut file = UploadFile::from_part_with_spool_threshold(part, 8).unwrap();
        futures_executor::block_on(async {
            file.seek(SeekFrom::Start(u64::MAX)).await.unwrap();
            assert_eq!(
                file.write(b"x").await.unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
            assert_eq!(file.size(), 1);
            assert!(!file.is_spooled());
            file.seek(SeekFrom::Start(4096)).await.unwrap();
            assert_eq!(file.write(b"").await.unwrap(), 0);
            assert!(!file.is_spooled());
            assert_eq!(file.write(b"xy").await.unwrap(), 2);
            assert!(file.is_spooled());
            file.seek(SeekFrom::End(-3)).await.unwrap();
            assert_eq!(file.read(None).await.unwrap(), b"\0xy");
            file.seek(SeekFrom::Start(0)).await.unwrap();
            assert_eq!(file.read(Some(2)).await.unwrap(), b"a\0");
        });
    }

    #[test]
    fn test_upload_file_seek_before_start_is_error() {
        let part = Part {
            name: "file".to_string(),
            filename: Some("note.txt".to_string()),
            content_type: Some("text/plain".to_string()),
            data: b"hello".to_vec(),
            headers: HashMap::new(),
            spooled_path: None,
            spooled_len: None,
        };

        let mut file = UploadFile::from_part(part).expect("expected file");
        let err = futures_executor::block_on(file.seek(SeekFrom::Current(-10)))
            .expect_err("seek should fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn test_incremental_parse_with_chunked_input() {
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"field1\"\r\n",
            "\r\n",
            "value1\r\n",
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hello-stream\r\n",
            "------boundary--\r\n"
        )
        .as_bytes()
        .to_vec();

        let parser = MultipartParser::new(boundary, MultipartConfig::default());
        let mut state = MultipartStreamState::default();
        let mut buffer = Vec::new();
        let mut parts = Vec::new();

        for chunk in body.chunks(5) {
            buffer.extend_from_slice(chunk);
            let mut parsed = parser
                .parse_incremental(&mut buffer, &mut state, false)
                .expect("incremental parse");
            parts.append(&mut parsed);
        }

        let mut tail = parser
            .parse_incremental(&mut buffer, &mut state, true)
            .expect("final parse");
        parts.append(&mut tail);

        assert!(state.is_done());
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].name, "field1");
        assert_eq!(parts[0].text(), Some("value1"));
        assert_eq!(parts[1].name, "file");
        assert_eq!(parts[1].filename.as_deref(), Some("test.txt"));
        assert_eq!(parts[1].data, b"hello-stream".to_vec());
        assert!(buffer.is_empty());
    }

    #[test]
    fn delimiter_lines_preserve_binary_payloads_at_every_chunk_size() {
        let body = concat!(
            "mail preamble\r\n--b \t\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"data\"\r\n\r\n",
            "--b\r\nleading marker\r\n--b--notes\r\nmid\r\n--b \tX\r\nend",
            "\r\n--b\r\nContent-Disposition: form-data; name=\"empty\"\r\n\r\n",
            "\r\n--b-- \t\r\nignored epilogue"
        );
        let expected: &[u8] = b"--b\r\nleading marker\r\n--b--notes\r\nmid\r\n--b \tX\r\nend";
        let parser = MultipartParser::new("b", MultipartConfig::new().spool_threshold(4));
        let complete = parser.parse(body.as_bytes()).unwrap();
        assert_eq!(complete.len(), 2);
        assert_eq!(complete[0].data, expected);
        assert_eq!(complete[1].text(), Some(""));

        for chunk_size in 1..=body.len() {
            let mut buffer = Vec::new();
            let mut state = MultipartStreamState::default();
            let mut parts = Vec::new();
            for chunk in body.as_bytes().chunks(chunk_size) {
                buffer.extend_from_slice(chunk);
                parts.extend(
                    parser
                        .parse_incremental(&mut buffer, &mut state, false)
                        .unwrap(),
                );
            }
            parts.extend(
                parser
                    .parse_incremental(&mut buffer, &mut state, true)
                    .unwrap(),
            );
            assert!(state.is_done());
            assert!(buffer.is_empty());
            assert_eq!(parts.len(), 2, "chunk size {chunk_size}");
            assert_eq!(
                parts[0].bytes().unwrap(),
                expected,
                "chunk size {chunk_size}"
            );
            assert_eq!(parts[1].text(), Some(""));
        }
    }

    #[test]
    fn final_delimiter_without_line_ending_waits_for_eof() {
        let parser = MultipartParser::new("b", MultipartConfig::new());
        let body = b"--b\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\nvalue\r\n--b--";
        let mut buffer = body.to_vec();
        let mut state = MultipartStreamState::default();
        assert!(
            parser
                .parse_incremental(&mut buffer, &mut state, false)
                .unwrap()
                .is_empty()
        );
        assert!(!state.is_done());
        let parts = parser
            .parse_incremental(&mut buffer, &mut state, true)
            .unwrap();
        assert_eq!(parts[0].text(), Some("value"));
        assert!(state.is_done());
        assert!(buffer.is_empty());
        assert_eq!(parser.parse(body).unwrap()[0].text(), Some("value"));
    }

    #[test]
    fn incremental_field_limit_applies_before_reading_an_extra_upload() {
        let parser = MultipartParser::new("b", MultipartConfig::new().max_fields(1));
        let mut buffer =
            b"--b\r\nContent-Disposition: form-data; name=\"x\"\r\n\r\na\r\n--b\r\n".to_vec();
        let mut state = MultipartStreamState::default();
        assert!(matches!(
            parser.parse_incremental(&mut buffer, &mut state, false),
            Err(MultipartError::TooManyFields { count: 2, max: 1 })
        ));
    }

    #[test]
    fn test_incremental_parse_keeps_buffer_bounded_for_large_streamed_file() {
        let boundary = "----boundary";
        let payload = vec![b'x'; 256 * 1024];

        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"large.bin\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: application/octet-stream\r\n");
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&payload);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let parser =
            MultipartParser::new(boundary, MultipartConfig::default().spool_threshold(1024));
        let mut state = MultipartStreamState::default();
        let mut buffer = Vec::new();
        let mut parts = Vec::new();
        let mut max_buffer_len = 0usize;

        for chunk in body.chunks(513) {
            buffer.extend_from_slice(chunk);
            let mut parsed = parser
                .parse_incremental(&mut buffer, &mut state, false)
                .expect("incremental parse");
            parts.append(&mut parsed);
            max_buffer_len = max_buffer_len.max(buffer.len());
        }

        let mut tail = parser
            .parse_incremental(&mut buffer, &mut state, true)
            .expect("final parse");
        parts.append(&mut tail);

        assert!(state.is_done());
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].name, "file");
        assert_eq!(parts[0].filename.as_deref(), Some("large.bin"));
        assert!(parts[0].is_spooled());
        let spooled_path = parts[0].spooled_path().expect("spooled path").to_path_buf();
        assert!(parts[0].data.is_empty());
        assert_eq!(parts[0].bytes().expect("read spooled bytes"), payload);
        drop(parts);
        assert!(!spooled_path.exists());

        // During streamed parsing, parser buffer should stay bounded rather than
        // growing with the whole payload size.
        assert!(
            max_buffer_len < 8 * 1024,
            "incremental parser buffer grew too large: {max_buffer_len}"
        );
    }

    #[test]
    fn named_file_list_transfers_its_spool_and_keeps_interleaved_fields() {
        let parser = MultipartParser::new("b", MultipartConfig::new().spool_threshold(1));
        let mut state = MultipartStreamState::default();
        let mut buffer = concat!(
            "--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"first\"\r\n\r\nabc\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhello\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"next\"\r\n\r\nz\r\n--b--\r\n"
        ).as_bytes().to_vec();
        let parts = parser
            .parse_incremental(&mut buffer, &mut state, true)
            .unwrap();
        let path = parts[0].spooled_path().unwrap().to_path_buf();
        let mut form = MultipartForm::from_parts_with_spool_threshold(parts, 1);
        let files = Vec::<UploadFile>::required(&mut form, "f").unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].spooled_path(), Some(path.as_path()));
        assert_eq!(files[0].filename, "first");
        assert_eq!(files[1].filename, "next");
        assert_eq!(form.get_field("note"), Some("hello"));
        assert!(UploadFile::optional(&mut form, "f").unwrap().is_none());
        drop(form);
        assert_eq!(files[0].bytes().unwrap(), b"abc");
        drop(files);
        assert!(!path.exists());
    }

    #[test]
    fn scalar_files_select_last_value_and_lists_locate_text_parts() {
        let parser = MultipartParser::new("b", MultipartConfig::new());
        let body = concat!(
            "--b\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a\"\r\n\r\na\r\n",
            "--b\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\ntext\r\n--b--\r\n",
        )
        .as_bytes();
        let mut form = MultipartForm::from_parts(parser.parse(body).unwrap());
        assert_eq!(
            UploadFile::required(&mut form, "f").unwrap_err(),
            FileFieldError::ExpectedFile {
                name: "f".into(),
                index: None
            }
        );
        assert_eq!(
            UploadFile::required(&mut form, "missing").unwrap_err(),
            FileFieldError::Missing("missing".into())
        );
        let mut form = MultipartForm::from_parts(parser.parse(body).unwrap());
        assert_eq!(
            Vec::<UploadFile>::optional(&mut form, "f").unwrap_err(),
            FileFieldError::ExpectedFile {
                name: "f".into(),
                index: Some(1)
            }
        );
    }

    #[test]
    fn later_parse_error_cleans_completed_spooled_part() {
        let parser = MultipartParser::new("b", MultipartConfig::new().spool_threshold(1));
        let mut state = MultipartStreamState::default();
        let mut buffer =
            b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\n0123456789012345".to_vec();
        assert!(
            parser
                .parse_incremental(&mut buffer, &mut state, false)
                .unwrap()
                .is_empty()
        );
        let PartStreamingStorage::SpooledTempFile { path, .. } =
            &state.current_part.as_ref().unwrap().storage
        else {
            panic!("file should have spooled");
        };
        let path = path.0.clone();
        assert!(path.exists());
        // Finish the file and encounter a malformed field in the same parser call.
        buffer.extend_from_slice(b"\r\n--b\r\nContent-Type: text/plain\r\n\r\nbad\r\n--b--\r\n");
        assert!(matches!(
            parser.parse_incremental(&mut buffer, &mut state, true),
            Err(MultipartError::MissingContentDisposition)
        ));
        assert!(!path.exists());
    }

    #[test]
    fn cloned_parts_and_mutable_uploads_have_independent_lifetimes() {
        let parser = MultipartParser::new("b", MultipartConfig::new().spool_threshold(1));
        let mut buffer = b"--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\nhello\r\n--b--\r\n".to_vec();
        let parts = parser
            .parse_incremental(&mut buffer, &mut MultipartStreamState::default(), true)
            .unwrap();
        let form = MultipartForm::from_parts(parts);
        let part = form.parts()[0].clone();
        let path = part.spooled_path().unwrap().to_owned();
        let mut upload = form.into_files().pop().unwrap();
        assert_ne!(upload.spooled_path(), Some(path.as_path()));
        futures_executor::block_on(upload.write(b"X")).unwrap();
        assert_eq!(part.bytes().unwrap(), b"hello");
        futures_executor::block_on(upload.close()).unwrap();
        assert!(path.exists());
        drop(part);
        assert!(!path.exists());
    }

    #[test]
    fn test_multipart_form_drop_cleans_spooled_parts() {
        let boundary = "----boundary";
        let payload = vec![b'z'; 32 * 1024];

        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"drop.bin\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: application/octet-stream\r\n");
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(&payload);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let parser =
            MultipartParser::new(boundary, MultipartConfig::default().spool_threshold(1024));
        let mut state = MultipartStreamState::default();
        let mut buffer = Vec::new();
        let mut parts = Vec::new();
        for chunk in body.chunks(257) {
            buffer.extend_from_slice(chunk);
            let mut parsed = parser
                .parse_incremental(&mut buffer, &mut state, false)
                .expect("incremental parse");
            parts.append(&mut parsed);
        }
        let mut tail = parser
            .parse_incremental(&mut buffer, &mut state, true)
            .expect("final parse");
        parts.append(&mut tail);

        assert_eq!(parts.len(), 1);
        assert!(parts[0].is_spooled());
        let spooled_path = parts[0].spooled_path().expect("spooled path").to_path_buf();
        assert!(spooled_path.exists());

        let form = MultipartForm::from_parts_with_spool_threshold(parts, 1024);
        drop(form);

        assert!(
            !spooled_path.exists(),
            "dropping multipart form should clean spooled part file"
        );
    }
}
