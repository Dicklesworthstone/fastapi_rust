//! A single HTTP media type, following RFC 9110 sections 5.6 and 8.3.1.
//!
//! This parses field bytes, not an Accept list. Callers must separately enforce
//! Content-Type field cardinality. Parameter values retain their case and bytes;
//! interpreting a charset, boundary, or other parameter belongs to its consumer.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::hash::{Hash, Hasher};

/// A syntactically valid media type and its unambiguous parameters.
///
/// Type, subtype, names, and unescaped values borrow the original field. Quoted
/// pairs are decoded into an owned value only when an escape is present. HTTP
/// quoted strings may contain HTAB and opaque bytes above ASCII; all other
/// controls, including CR, LF, NUL, and DEL, are rejected.
#[derive(Debug, Clone)]
pub struct MediaType<'a> {
    type_: &'a str,
    subtype: &'a str,
    parameters: Vec<(&'a str, Cow<'a, [u8]>)>,
}

impl<'a> MediaType<'a> {
    /// Parse exactly one media type, allowing surrounding HTTP whitespace.
    ///
    /// Empty semicolon slots are valid HTTP parameter syntax. Named parameters
    /// require an adjacent `=` and a token or complete quoted value. Repeated
    /// parameter names are rejected case-insensitively, even for equal values,
    /// so different consumers cannot select different charsets or boundaries.
    ///
    /// # Errors
    ///
    /// Returns the malformed token, delimiter, quoted value, or duplicate
    /// parameter's byte location. Comma-separated media lists are rejected.
    pub fn parse(input: &'a [u8]) -> Result<Self, MediaTypeError> {
        let mut parser = Parser { input, offset: 0 };
        parser.skip_whitespace();
        let type_ = parser.token(ErrorKind::Type)?;
        parser.expect(b'/', ErrorKind::Slash)?;
        let subtype = parser.token(ErrorKind::Subtype)?;
        let mut parameters = Vec::new();
        let mut names = HashSet::new();

        loop {
            parser.skip_whitespace();
            if parser.peek().is_none() {
                break;
            }
            parser.expect(b';', ErrorKind::Separator)?;
            parser.skip_whitespace();
            if matches!(parser.peek(), None | Some(b';')) {
                continue;
            }
            let name_offset = parser.offset;
            let name = parser.token(ErrorKind::ParameterName)?;
            parser.expect(b'=', ErrorKind::Equals)?;
            let value = if parser.peek() == Some(b'"') {
                parser.quoted_value()?
            } else {
                Cow::Borrowed(parser.token(ErrorKind::ParameterValue)?.as_bytes())
            };
            if !names.insert(ParameterName(name)) {
                return Err(MediaTypeError {
                    offset: name_offset,
                    kind: ErrorKind::Duplicate,
                });
            }
            parameters.push((name, value));
        }

        Ok(Self {
            type_,
            subtype,
            parameters,
        })
    }

    /// Return the original ASCII spelling of the type token.
    #[must_use]
    pub const fn type_(&self) -> &'a str {
        self.type_
    }

    /// Return the original ASCII spelling of the subtype token.
    #[must_use]
    pub const fn subtype(&self) -> &'a str {
        self.subtype
    }

    /// Compare the exact type and subtype, ignoring ASCII case and parameters.
    /// This does not perform Accept-style wildcard matching.
    #[must_use]
    pub fn matches(&self, type_: &str, subtype: &str) -> bool {
        self.type_.eq_ignore_ascii_case(type_) && self.subtype.eq_ignore_ascii_case(subtype)
    }

    /// Recognize application/json and application subtypes with a +json suffix.
    /// The structured-suffix form must have a nonempty subtype prefix.
    #[must_use]
    pub fn is_json(&self) -> bool {
        self.type_.eq_ignore_ascii_case("application")
            && (self.subtype.eq_ignore_ascii_case("json")
                || self
                    .subtype
                    .rsplit_once('+')
                    .is_some_and(|(prefix, suffix)| {
                        !prefix.is_empty() && suffix.eq_ignore_ascii_case("json")
                    }))
    }

    /// Find a parameter by its case-insensitive name, returning decoded bytes.
    /// Parameter values themselves are never lowercased or percent-decoded.
    #[must_use]
    pub fn parameter(&self, name: &str) -> Option<&[u8]> {
        self.parameters
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_ref())
    }

    /// Iterate parameter names and decoded values in their original order.
    pub fn parameters(&self) -> impl ExactSizeIterator<Item = (&str, &[u8])> + '_ {
        self.parameters
            .iter()
            .map(|(name, value)| (*name, value.as_ref()))
    }
}

/// Failure to parse one HTTP media type, without echoing untrusted field bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaTypeError {
    offset: usize,
    kind: ErrorKind,
}

impl MediaTypeError {
    /// Zero-based byte offset in the original field, or its length at EOF.
    #[must_use]
    pub const fn offset(self) -> usize {
        self.offset
    }

    /// A fixed explanation of the syntax or ambiguity error.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self.kind {
            ErrorKind::Type => "expected a media type token",
            ErrorKind::Slash => "expected '/' between media type and subtype",
            ErrorKind::Subtype => "expected a media subtype token",
            ErrorKind::Separator => "expected ';' before a parameter",
            ErrorKind::ParameterName => "expected a parameter name",
            ErrorKind::Equals => "expected '=' immediately after a parameter name",
            ErrorKind::ParameterValue => "expected a parameter value immediately after '='",
            ErrorKind::QuotedValue => "unterminated quoted parameter value",
            ErrorKind::QuotedCharacter => "invalid byte in quoted parameter value",
            ErrorKind::QuotedPair => "invalid or incomplete quoted pair",
            ErrorKind::Duplicate => "duplicate media type parameter",
        }
    }
}

impl fmt::Display for MediaTypeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = self.reason();
        let offset = self.offset;
        write!(formatter, "{reason} at byte {offset}")
    }
}

impl std::error::Error for MediaTypeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorKind {
    Type,
    Slash,
    Subtype,
    Separator,
    ParameterName,
    Equals,
    ParameterValue,
    QuotedValue,
    QuotedCharacter,
    QuotedPair,
    Duplicate,
}

// Borrow names while checking duplicates in expected linear time. Comparing
// every new name with every earlier name would make long field values quadratic.
#[derive(Eq)]
struct ParameterName<'a>(&'a str);

impl PartialEq for ParameterName<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Hash for ParameterName<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.0.len());
        for byte in self.0.bytes() {
            state.write_u8(byte.to_ascii_lowercase());
        }
    }
}

struct Parser<'a> {
    input: &'a [u8],
    offset: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.input.get(self.offset).copied()
    }

    fn error(&self, kind: ErrorKind) -> MediaTypeError {
        MediaTypeError {
            offset: self.offset,
            kind,
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.offset += 1;
        }
    }

    fn expect(&mut self, byte: u8, kind: ErrorKind) -> Result<(), MediaTypeError> {
        if self.peek() != Some(byte) {
            return Err(self.error(kind));
        }
        self.offset += 1;
        Ok(())
    }

    fn token(&mut self, kind: ErrorKind) -> Result<&'a str, MediaTypeError> {
        let start = self.offset;
        while self.peek().is_some_and(is_token_byte) {
            self.offset += 1;
        }
        if start == self.offset {
            return Err(self.error(kind));
        }
        // The token grammar admitted ASCII bytes only.
        std::str::from_utf8(&self.input[start..self.offset]).map_err(|_| self.error(kind))
    }

    fn quoted_value(&mut self) -> Result<Cow<'a, [u8]>, MediaTypeError> {
        self.expect(b'"', ErrorKind::QuotedValue)?;
        let start = self.offset;
        let mut decoded: Option<Vec<u8>> = None;
        while let Some(byte) = self.peek() {
            match byte {
                b'"' => {
                    let value = decoded.map_or_else(
                        || Cow::Borrowed(&self.input[start..self.offset]),
                        Cow::Owned,
                    );
                    self.offset += 1;
                    return Ok(value);
                }
                b'\\' => {
                    let prefix_end = self.offset;
                    self.offset += 1;
                    let escaped = self
                        .peek()
                        .filter(|byte| is_quoted_pair_byte(*byte))
                        .ok_or_else(|| self.error(ErrorKind::QuotedPair))?;
                    decoded
                        .get_or_insert_with(|| self.input[start..prefix_end].to_vec())
                        .push(escaped);
                    self.offset += 1;
                }
                b'\t' | b' ' | b'!' | b'#'..=b'[' | b']'..=b'~' | 0x80..=0xff => {
                    if let Some(value) = &mut decoded {
                        value.push(byte);
                    }
                    self.offset += 1;
                }
                _ => return Err(self.error(ErrorKind::QuotedCharacter)),
            }
        }
        Err(self.error(ErrorKind::QuotedValue))
    }
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_quoted_pair_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b' '..=b'~' | 0x80..=0xff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_borrowed_tokens_and_matches_case_insensitively() {
        let input = b" \tApPliCation/JsOn\t ";
        let media = MediaType::parse(input).unwrap();
        assert_eq!(media.type_(), "ApPliCation");
        assert_eq!(media.subtype(), "JsOn");
        assert!(media.matches("APPLICATION", "json"));
        assert!(!media.matches("text", "json"));
        assert!(!media.matches("application", "*"));
        assert!(media.is_json());
        assert_eq!(media.parameters().len(), 0);
        assert_eq!(media.type_().as_ptr(), input[2..].as_ptr());
    }

    #[test]
    fn json_detection_uses_the_complete_application_subtype() {
        for value in [
            "application/json",
            "APPLICATION/PROBLEM+JSON",
            "application/vnd.example.v2+json",
        ] {
            assert!(
                MediaType::parse(value.as_bytes()).unwrap().is_json(),
                "{value}"
            );
        }
        for value in [
            "text/json",
            "text/problem+json",
            "application/jsonp",
            "application/+json",
            "application/json+gzip",
            "application/vnd.json",
            "application/x-json",
            "text/plain;note=\"application/json\"",
        ] {
            assert!(
                !MediaType::parse(value.as_bytes()).unwrap().is_json(),
                "{value}"
            );
        }
    }

    #[test]
    fn form_matching_does_not_accept_substring_claims() {
        assert!(
            MediaType::parse(b"Application/X-WWW-Form-Urlencoded;charset=UTF-8")
                .unwrap()
                .matches("application", "x-www-form-urlencoded")
        );
        for value in [
            "application/x-www-form-urlencoded-evil",
            "text/plain;note=\"application/x-www-form-urlencoded\"",
            "application/x-www-form-urlencoded+json",
        ] {
            assert!(
                !MediaType::parse(value.as_bytes())
                    .unwrap()
                    .matches("application", "x-www-form-urlencoded")
            );
        }
    }

    #[test]
    fn token_and_quoted_values_have_equivalent_lookup() {
        let token = MediaType::parse(b"text/plain;CHARSET=Utf-8;mode=CaseSensitive").unwrap();
        let quoted =
            MediaType::parse(br#"text/plain;charset="Utf-8";mode="CaseSensitive""#).unwrap();
        assert_eq!(token.parameter("charset"), quoted.parameter("CHARSET"));
        assert_eq!(token.parameter("charset"), Some(b"Utf-8".as_slice()));
        assert_eq!(quoted.parameter("mode"), Some(b"CaseSensitive".as_slice()));
        assert!(quoted.parameter("missing").is_none());
        assert_eq!(
            token.parameters().collect::<Vec<_>>(),
            vec![
                ("CHARSET", b"Utf-8".as_slice()),
                ("mode", b"CaseSensitive".as_slice()),
            ]
        );
    }

    #[test]
    fn quoted_delimiters_and_pairs_are_value_bytes() {
        let media = MediaType::parse(
            br#"application/json;profile="a;b,c=\"d\"\\e";escaped="\n\;\,\x";empty="";file*=UTF-8''a%20b"#,
        ).unwrap();
        assert_eq!(
            media.parameter("profile"),
            Some(b"a;b,c=\"d\"\\e".as_slice())
        );
        assert_eq!(media.parameter("escaped"), Some(b"n;,x".as_slice()));
        assert_eq!(media.parameter("empty"), Some(b"".as_slice()));
        assert_eq!(media.parameter("file*"), Some(b"UTF-8''a%20b".as_slice()));
    }

    #[test]
    fn empty_semicolon_slots_and_http_whitespace_are_legal() {
        let media = MediaType::parse(b"\ttext/plain \t; ;\tcharset=utf-8;\t; ").unwrap();
        assert_eq!(media.parameters().len(), 1);
        assert_eq!(media.parameter("charset"), Some(b"utf-8".as_slice()));
        assert!(MediaType::parse(b"application/json;;;").unwrap().is_json());
        let tab = MediaType::parse(b"text/plain;v=\"a\tb\\\tc\"").unwrap();
        assert_eq!(tab.parameter("v"), Some(b"a\tb\tc".as_slice()));
    }

    #[test]
    fn whitespace_does_not_repair_tokens_or_equals() {
        for value in [
            "application /json",
            "application/ json",
            "application\t/json",
            "application/json; charset =utf-8",
            "application/json;charset= utf-8",
            "application/json;char set=utf-8",
            "application/json;charset=utf -8",
            "application/json;charset=\t\"utf-8\"",
            "application/json; charset\t=utf-8",
            "application/json\r\n ;charset=utf-8",
        ] {
            assert!(MediaType::parse(value.as_bytes()).is_err(), "{value:?}");
        }
    }

    #[test]
    fn duplicate_parameter_names_are_always_ambiguous() {
        for value in [
            "text/plain;charset=utf-8;charset=utf-8",
            "text/plain;Charset=utf-8;cHARSET=latin1",
            "text/plain;name=a;NAME=\"a\"",
            "text/plain;a=1;b=2;A=3",
        ] {
            let error = MediaType::parse(value.as_bytes()).unwrap_err();
            assert_eq!(error.reason(), "duplicate media type parameter");
        }
    }

    #[test]
    fn rejects_incomplete_fields_parameters_and_media_lists() {
        for value in [
            "",
            " \t",
            "application",
            "/json",
            "application/",
            "application//json",
            "application/json/extra",
            "application/json trailing",
            "application/json,text/plain",
            "application/json;v=ok,text/plain",
            "application/json;v=\"ok\",text/plain",
            "application/json;name",
            "application/json;=value",
            "application/json;name=",
            "application/json;name=;",
            "application/json;name=\"unterminated",
            "application/json;name=\"trailing\\",
            "application/json;name=\"a\"b",
            "application/json;name=\"a\"=b",
            "application/json (comment)",
        ] {
            let error = MediaType::parse(value.as_bytes()).unwrap_err();
            assert!(error.offset() <= value.len());
        }
    }

    #[test]
    fn all_disallowed_controls_are_rejected_in_every_context() {
        for byte in (0u8..=31)
            .chain(std::iter::once(127))
            .filter(|byte| *byte != b'\t')
        {
            for (prefix, suffix) in [
                (b"app".as_slice(), b"lication/json".as_slice()),
                (b"application/j".as_slice(), b"son".as_slice()),
                (b"text/plain;n".as_slice(), b"ame=value".as_slice()),
                (b"text/plain;v=x".as_slice(), b"y".as_slice()),
                (b"text/plain;v=\"x".as_slice(), b"y\"".as_slice()),
                (b"text/plain;v=\"x\\".as_slice(), b"y\"".as_slice()),
            ] {
                let mut input = prefix.to_vec();
                input.push(byte);
                input.extend_from_slice(suffix);
                assert!(
                    MediaType::parse(&input).is_err(),
                    "accepted control {byte:#04x}"
                );
            }
        }
    }

    #[test]
    fn quoted_obs_text_remains_opaque_but_tokens_are_ascii() {
        for byte in 0x80..=0xff {
            for prefix in [
                b"text/plain;label=\"".as_slice(),
                b"text/plain;label=\"\\".as_slice(),
            ] {
                let mut input = prefix.to_vec();
                input.extend_from_slice(&[byte, b'"']);
                let media = MediaType::parse(&input).unwrap();
                assert_eq!(media.parameter("label"), Some([byte].as_slice()));
            }
            for (prefix, suffix) in [
                (b"app".as_slice(), b"/json".as_slice()),
                (b"application/j".as_slice(), b"son".as_slice()),
                (b"text/plain;n".as_slice(), b"=x".as_slice()),
                (b"text/plain;v=".as_slice(), b"".as_slice()),
            ] {
                let mut input = prefix.to_vec();
                input.push(byte);
                input.extend_from_slice(suffix);
                assert!(MediaType::parse(&input).is_err());
            }
        }
    }

    #[test]
    fn http_token_punctuation_is_accepted_without_wildcard_matching() {
        let token = "!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        let input = format!("{token}/{token};{token}={token}");
        let media = MediaType::parse(input.as_bytes()).unwrap();
        assert_eq!(media.parameter(token), Some(token.as_bytes()));
        assert!(media.matches(token, token));
        let wildcard = MediaType::parse(b"*/*").unwrap();
        assert!(!wildcard.matches("application", "json"));
        assert!(!wildcard.is_json());
    }

    #[test]
    fn error_offsets_describe_original_input_without_echoing_it() {
        let input = b" application/json; charset =utf-8";
        let error = MediaType::parse(input).unwrap_err();
        assert_eq!(error.offset(), b" application/json; charset".len());
        assert_eq!(
            error.reason(),
            "expected '=' immediately after a parameter name"
        );
        assert!(error.to_string().ends_with("at byte 26"));
        assert!(!error.to_string().contains("utf-8"));
        let eof = MediaType::parse(b"text/plain;v=\"").unwrap_err();
        assert_eq!(eof.offset(), b"text/plain;v=\"".len());
    }

    #[test]
    fn many_distinct_parameters_and_late_duplicates_are_handled() {
        use std::fmt::Write as _;
        let mut input = String::from("application/json");
        for index in 0..1_000 {
            write!(input, ";key{index}=value{index}").unwrap();
        }
        let media = MediaType::parse(input.as_bytes()).unwrap();
        assert_eq!(media.parameters().len(), 1_000);
        assert_eq!(media.parameter("KEY999"), Some(b"value999".as_slice()));
        input.push_str(";KeY0=again");
        assert_eq!(
            MediaType::parse(input.as_bytes()).unwrap_err().reason(),
            "duplicate media type parameter"
        );
    }
}
