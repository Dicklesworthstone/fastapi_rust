//! HTTP Range request parsing and response generation (RFC 7233).
//!
//! This module provides support for:
//!
//! - Parsing `Range` headers (bytes=start-end, bytes=start-, bytes=-suffix)
//! - Validating ranges against resource sizes
//! - Generating `Content-Range` headers
//! - Building 206 Partial Content responses
//! - Handling 416 Range Not Satisfiable errors
//!
//! # Example
//!
//! ```ignore
//! use fastapi_http::range::{ByteRange, parse_range_header};
//!
//! let range_header = "bytes=0-499";
//! let file_size = 1000;
//!
//! match parse_range_header(range_header, file_size) {
//!     Ok(ranges) => {
//!         // Handle partial content response
//!         for range in ranges {
//!             println!("Serve bytes {}-{}", range.start, range.end);
//!         }
//!     }
//!     Err(e) => {
//!         // Return 416 Range Not Satisfiable
//!     }
//! }
//! ```

// Share one implementation with core handlers without making core depend on HTTP.
pub use fastapi_core::range::{
    ByteRange, IfRangeResult, RangeError, RangeSpec, accept_ranges_bytes, check_if_range,
    content_range_unsatisfiable, parse_range_header, parse_range_spec, supports_ranges,
};

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================================
    // ByteRange tests
    // =========================================================================

    #[test]
    fn byte_range_new() {
        let range = ByteRange::new(0, 499);
        assert_eq!(range.start, 0);
        assert_eq!(range.end, 499);
    }

    #[test]
    fn byte_range_len() {
        let range = ByteRange::new(0, 499);
        assert_eq!(range.len(), 500);

        let range = ByteRange::new(0, 0);
        assert_eq!(range.len(), 1);

        let range = ByteRange::new(100, 199);
        assert_eq!(range.len(), 100);
    }

    #[test]
    fn byte_range_content_range_header() {
        let range = ByteRange::new(0, 499);
        assert_eq!(range.content_range_header(1000), "bytes 0-499/1000");

        let range = ByteRange::new(500, 999);
        assert_eq!(range.content_range_header(1000), "bytes 500-999/1000");
    }

    #[test]
    fn byte_range_display() {
        let range = ByteRange::new(0, 499);
        assert_eq!(format!("{range}"), "0-499");
    }

    #[test]
    #[should_panic(expected = "start must be <= end")]
    fn byte_range_invalid() {
        let _ = ByteRange::new(500, 100);
    }

    // =========================================================================
    // RangeSpec tests
    // =========================================================================

    #[test]
    fn range_spec_from_to_valid() {
        let spec = RangeSpec::FromTo { start: 0, end: 499 };
        let range = spec.resolve(1000).unwrap();
        assert_eq!(range.start, 0);
        assert_eq!(range.end, 499);
    }

    #[test]
    fn range_spec_from_to_clamped() {
        // End exceeds resource size, should be clamped
        let spec = RangeSpec::FromTo {
            start: 0,
            end: 9999,
        };
        let range = spec.resolve(1000).unwrap();
        assert_eq!(range.start, 0);
        assert_eq!(range.end, 999);
    }

    #[test]
    fn range_spec_from_to_not_satisfiable() {
        let spec = RangeSpec::FromTo {
            start: 1000,
            end: 1500,
        };
        let err = spec.resolve(1000).unwrap_err();
        assert_eq!(
            err,
            RangeError::NotSatisfiable {
                resource_size: 1000
            }
        );
    }

    #[test]
    fn range_spec_from_valid() {
        let spec = RangeSpec::From { start: 500 };
        let range = spec.resolve(1000).unwrap();
        assert_eq!(range.start, 500);
        assert_eq!(range.end, 999);
    }

    #[test]
    fn range_spec_from_not_satisfiable() {
        let spec = RangeSpec::From { start: 1000 };
        let err = spec.resolve(1000).unwrap_err();
        assert_eq!(
            err,
            RangeError::NotSatisfiable {
                resource_size: 1000
            }
        );
    }

    #[test]
    fn range_spec_suffix_valid() {
        let spec = RangeSpec::Suffix { length: 100 };
        let range = spec.resolve(1000).unwrap();
        assert_eq!(range.start, 900);
        assert_eq!(range.end, 999);
    }

    #[test]
    fn range_spec_suffix_exceeds_size() {
        // Suffix larger than resource, returns entire resource
        let spec = RangeSpec::Suffix { length: 2000 };
        let range = spec.resolve(1000).unwrap();
        assert_eq!(range.start, 0);
        assert_eq!(range.end, 999);
    }

    #[test]
    fn range_spec_suffix_zero() {
        let spec = RangeSpec::Suffix { length: 0 };
        let err = spec.resolve(1000).unwrap_err();
        assert_eq!(
            err,
            RangeError::NotSatisfiable {
                resource_size: 1000
            }
        );
    }

    #[test]
    fn range_spec_empty_resource() {
        let spec = RangeSpec::From { start: 0 };
        let err = spec.resolve(0).unwrap_err();
        assert_eq!(err, RangeError::NotSatisfiable { resource_size: 0 });
    }

    // =========================================================================
    // parse_range_header tests
    // =========================================================================

    #[test]
    fn parse_range_from_to() {
        let ranges = parse_range_header("bytes=0-499", 1000).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, 499);
        assert_eq!(ranges[0].len(), 500);
    }

    #[test]
    fn parse_range_from() {
        let ranges = parse_range_header("bytes=500-", 1000).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 500);
        assert_eq!(ranges[0].end, 999);
    }

    #[test]
    fn parse_range_suffix() {
        let ranges = parse_range_header("bytes=-100", 1000).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 900);
        assert_eq!(ranges[0].end, 999);
    }

    #[test]
    fn parse_range_with_spaces() {
        let ranges = parse_range_header("  bytes = 0 - 499  ", 1000).unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].start, 0);
        assert_eq!(ranges[0].end, 499);
    }

    #[test]
    fn parse_range_invalid_unit() {
        let err = parse_range_header("items=0-10", 100).unwrap_err();
        assert!(matches!(err, RangeError::UnsupportedUnit(_)));
    }

    #[test]
    fn parse_range_multiple_ranges() {
        let ranges = parse_range_header("bytes=0-10, 20-30", 100).unwrap();
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0], ByteRange::new(0, 10));
        assert_eq!(ranges[1], ByteRange::new(20, 30));
    }

    #[test]
    fn parse_range_too_many_ranges_rejected() {
        let header = (0..17)
            .map(|i| format!("{i}-{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let header = format!("bytes={header}");
        let err = parse_range_header(&header, 1000).unwrap_err();
        assert_eq!(err, RangeError::MultipleRangesNotSupported);
    }

    #[test]
    fn parse_range_invalid_syntax_no_equals() {
        let err = parse_range_header("bytes 0-10", 100).unwrap_err();
        assert!(matches!(err, RangeError::InvalidSyntax(_)));
    }

    #[test]
    fn parse_range_invalid_syntax_no_dash() {
        let err = parse_range_header("bytes=100", 100).unwrap_err();
        assert!(matches!(err, RangeError::InvalidSyntax(_)));
    }

    #[test]
    fn parse_range_invalid_start() {
        let err = parse_range_header("bytes=abc-100", 1000).unwrap_err();
        assert!(matches!(err, RangeError::InvalidSyntax(_)));
    }

    #[test]
    fn parse_range_invalid_end() {
        let err = parse_range_header("bytes=0-xyz", 1000).unwrap_err();
        assert!(matches!(err, RangeError::InvalidSyntax(_)));
    }

    #[test]
    fn parse_range_not_satisfiable() {
        let err = parse_range_header("bytes=1000-2000", 500).unwrap_err();
        assert_eq!(err, RangeError::NotSatisfiable { resource_size: 500 });
    }

    // =========================================================================
    // Helper function tests
    // =========================================================================

    #[test]
    fn test_accept_ranges_bytes() {
        assert_eq!(accept_ranges_bytes(), "bytes");
    }

    #[test]
    fn test_content_range_unsatisfiable() {
        assert_eq!(content_range_unsatisfiable(1000), "bytes */1000");
    }

    #[test]
    fn test_supports_ranges() {
        assert!(supports_ranges(Some("bytes")));
        assert!(supports_ranges(Some("Bytes")));
        assert!(supports_ranges(Some("bytes, other")));
        assert!(!supports_ranges(Some("none")));
        assert!(!supports_ranges(Some("None")));
        assert!(!supports_ranges(Some("items")));
        assert!(!supports_ranges(Some("")));
        assert!(!supports_ranges(Some("   ")));
        assert!(!supports_ranges(None));
    }

    // =========================================================================
    // RangeError Display tests
    // =========================================================================

    #[test]
    fn range_error_display() {
        let err = RangeError::InvalidSyntax("test".to_string());
        assert!(format!("{err}").contains("invalid range syntax"));

        let err = RangeError::UnsupportedUnit("items".to_string());
        assert!(format!("{err}").contains("unsupported range unit: items"));

        let err = RangeError::NotSatisfiable { resource_size: 500 };
        assert!(format!("{err}").contains("range not satisfiable"));

        let err = RangeError::MultipleRangesNotSupported;
        assert!(format!("{err}").contains("too many ranges requested"));
    }

    // =========================================================================
    // If-Range tests
    // =========================================================================

    #[test]
    fn if_range_etag_match() {
        let result = check_if_range("\"abc123\"", Some("\"abc123\""), None);
        assert_eq!(result, IfRangeResult::ServePartial);
    }

    #[test]
    fn if_range_etag_mismatch() {
        let result = check_if_range("\"abc123\"", Some("\"def456\""), None);
        assert_eq!(result, IfRangeResult::ServeFull);
    }

    #[test]
    fn if_range_etag_no_current() {
        let result = check_if_range("\"abc123\"", None, None);
        assert_eq!(result, IfRangeResult::ServeFull);
    }

    #[test]
    fn if_range_weak_etag_never_matches() {
        // Weak ETag in If-Range
        let result = check_if_range("W/\"abc123\"", Some("W/\"abc123\""), None);
        assert_eq!(result, IfRangeResult::ServeFull);

        // Weak ETag in current
        let result = check_if_range("\"abc123\"", Some("W/\"abc123\""), None);
        assert_eq!(result, IfRangeResult::ServeFull);
    }

    #[test]
    fn if_range_date_match() {
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        let result = check_if_range(date, None, Some(date));
        assert_eq!(result, IfRangeResult::ServePartial);
    }

    #[test]
    fn if_range_date_mismatch() {
        let result = check_if_range(
            "Wed, 21 Oct 2015 07:28:00 GMT",
            None,
            Some("Thu, 22 Oct 2015 07:28:00 GMT"),
        );
        assert_eq!(result, IfRangeResult::ServeFull);
    }

    #[test]
    fn if_range_date_no_current() {
        let result = check_if_range("Wed, 21 Oct 2015 07:28:00 GMT", None, None);
        assert_eq!(result, IfRangeResult::ServeFull);
    }

    #[test]
    fn if_range_empty_header() {
        let result = check_if_range("", None, None);
        assert_eq!(result, IfRangeResult::ServePartial);
    }

    #[test]
    fn if_range_whitespace_trimmed() {
        let result = check_if_range("  \"abc123\"  ", Some("\"abc123\""), None);
        assert_eq!(result, IfRangeResult::ServePartial);
    }
}
