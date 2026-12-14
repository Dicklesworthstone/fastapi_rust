//! Validation helper functions for the `#[derive(Validate)]` macro.
//!
//! These functions provide runtime validation for common constraints like
//! email format, URL format, and regex pattern matching.

use crate::error::{LocItem, ValidationErrors};

/// Trait for types that can be validated.
///
/// Types implementing this trait can have their values checked against
/// defined constraints, returning validation errors if any constraints
/// are violated.
///
/// # Deriving
///
/// Use the `#[derive(Validate)]` macro from `fastapi_macros` to automatically
/// implement this trait based on field attributes.
///
/// # Example
///
/// ```ignore
/// use fastapi_macros::Validate;
/// use fastapi_core::validation::Validate;
///
/// #[derive(Validate)]
/// struct CreateUser {
///     #[validate(email)]
///     email: String,
///     #[validate(length(min = 3, max = 50))]
///     username: String,
/// }
///
/// let user = CreateUser {
///     email: "test@example.com".to_string(),
///     username: "testuser".to_string(),
/// };
///
/// assert!(user.validate().is_ok());
/// ```
pub trait Validate {
    /// Validate this value against all defined constraints.
    ///
    /// # Errors
    ///
    /// Returns `ValidationErrors` if any constraints are violated.
    fn validate(&self) -> Result<(), Box<ValidationErrors>>;
}

/// Primitive numeric values accepted by numeric validators.
#[doc(hidden)]
pub trait ValidationNumber: Copy + Default + PartialOrd {
    /// Absolute decimal coefficient and power of ten, or None for non-finite values.
    fn decimal_parts(self) -> Option<(u128, i32)>;
}

/// A numeric field's present value, after resolving optional wrappers.
///
/// The associated type retains the primitive's precision and gives expression
/// constraints such as `multiple_of = LIMIT` their ordinary Rust type context.
/// Aliases and generic fields use the same implementation as their actual type.
pub trait ValidationNumberValue {
    /// Primitive passed to the exact numeric validators.
    type Number: ValidationNumber + std::fmt::Display + serde::Serialize;

    /// Return the present number. Non-finite numbers remain present so the
    /// validator can reject them; only an absent optional value returns `None`.
    fn validation_number(&self) -> Option<Self::Number>;
}

macro_rules! integer_parts {
    ($($ty:ty => $abs:expr),+ $(,)?) => {$(
        impl ValidationNumber for $ty {
            fn decimal_parts(self) -> Option<(u128, i32)> {
                Some((($abs)(self) as u128, 0))
            }
        }

        impl ValidationNumberValue for $ty {
            type Number = Self;

            fn validation_number(&self) -> Option<Self::Number> {
                Some(*self)
            }
        }
    )+};
}

integer_parts!(
    u8 => |v| v, u16 => |v| v, u32 => |v| v, u64 => |v| v,
    u128 => |v| v, usize => |v| v, i8 => i8::unsigned_abs, i16 => i16::unsigned_abs,
    i32 => i32::unsigned_abs, i64 => i64::unsigned_abs, i128 => i128::unsigned_abs,
    isize => isize::unsigned_abs,
);

macro_rules! float_parts {
    ($ty:ty) => {
        impl ValidationNumber for $ty {
            fn decimal_parts(self) -> Option<(u128, i32)> {
                if !self.is_finite() {
                    return None;
                }
                // Use the shortest round-tripping decimal at the source precision.
                // Promoting f32 to f64 first would change its JSON decimal value.
                let text = format!("{:e}", self.abs());
                let (digits, exponent) = text.split_once('e')?;
                let fraction = digits.split_once('.').map_or(0, |(_, frac)| frac.len());
                let coefficient = digits
                    .bytes()
                    .filter(u8::is_ascii_digit)
                    .fold(0u128, |n, digit| n * 10 + u128::from(digit - b'0'));
                Some((
                    coefficient,
                    exponent.parse::<i32>().ok()? - i32::try_from(fraction).ok()?,
                ))
            }
        }

        impl ValidationNumberValue for $ty {
            type Number = Self;

            fn validation_number(&self) -> Option<Self::Number> {
                Some(*self)
            }
        }
    };
}
float_parts!(f32);
float_parts!(f64);

impl<T: ValidationNumberValue> ValidationNumberValue for Option<T> {
    type Number = T::Number;

    fn validation_number(&self) -> Option<Self::Number> {
        self.as_ref()
            .and_then(ValidationNumberValue::validation_number)
    }
}

impl<T: ValidationNumberValue + ?Sized> ValidationNumberValue for &T {
    type Number = T::Number;

    fn validation_number(&self) -> Option<Self::Number> {
        (**self).validation_number()
    }
}

impl<T: ValidationNumberValue + ?Sized> ValidationNumberValue for &mut T {
    type Number = T::Number;

    fn validation_number(&self) -> Option<Self::Number> {
        (**self).validation_number()
    }
}

impl<T: ValidationNumberValue + ?Sized> ValidationNumberValue for Box<T> {
    type Number = T::Number;

    fn validation_number(&self) -> Option<Self::Number> {
        (**self).validation_number()
    }
}

impl<T: ValidationNumberValue + ?Sized> ValidationNumberValue for std::sync::Arc<T> {
    type Number = T::Number;

    fn validation_number(&self) -> Option<Self::Number> {
        (**self).validation_number()
    }
}

impl<T: ValidationNumberValue + ?Sized> ValidationNumberValue for std::rc::Rc<T> {
    type Number = T::Number;

    fn validation_number(&self) -> Option<Self::Number> {
        (**self).validation_number()
    }
}

/// An exact signed JSON decimal value used by generated range checks.
///
/// Keeping the coefficient and exponent separate avoids rounding wide integers
/// to binary64 and avoids expanding very large or small float exponents.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct ValidationNumberParts {
    negative: bool,
    coefficient: u128,
    exponent: i32,
}

impl ValidationNumberParts {
    /// Construct the value `(-1)^negative * coefficient * 10^exponent`.
    #[must_use]
    pub const fn from_decimal_parts(negative: bool, coefficient: u128, exponent: i32) -> Self {
        Self {
            negative: negative && coefficient != 0,
            coefficient,
            exponent,
        }
    }

    /// Read a primitive at its original precision; non-finite floats are rejected.
    pub fn from_number<T: ValidationNumber>(value: T) -> Option<Self> {
        let (coefficient, exponent) = value.decimal_parts()?;
        Some(Self::from_decimal_parts(
            value < T::default(),
            coefficient,
            exponent,
        ))
    }

    /// Compare mathematical decimal values without multiplication or overflow.
    #[must_use]
    pub fn compare(self, other: Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;

        if self.negative != other.negative {
            return if self.negative {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        let magnitude = self.compare_magnitude(other);
        if self.negative {
            magnitude.reverse()
        } else {
            magnitude
        }
    }

    fn compare_magnitude(self, other: Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;

        if self.exponent == other.exponent || self.coefficient == 0 || other.coefficient == 0 {
            return self.coefficient.cmp(&other.coefficient);
        }
        let left_digits = self.coefficient.ilog10() + 1;
        let right_digits = other.coefficient.ilog10() + 1;
        let left_order = i64::from(self.exponent) + i64::from(left_digits);
        let right_order = i64::from(other.exponent) + i64::from(right_digits);
        match left_order.cmp(&right_order) {
            Ordering::Equal => {}
            ordering => return ordering,
        }
        if left_digits > right_digits {
            return other.compare_magnitude(self).reverse();
        }
        // Dividing the longer coefficient is safe even when padding the shorter
        // coefficient with zeros would exceed u128::MAX. At most 38 digits differ.
        let divisor = 10u128.pow(right_digits - left_digits);
        match self.coefficient.cmp(&(other.coefficient / divisor)) {
            Ordering::Equal if !other.coefficient.is_multiple_of(divisor) => Ordering::Less,
            ordering => ordering,
        }
    }
}

/// Test exact divisibility of the two JSON decimal values, without forming a
/// floating quotient or expanding a large decimal exponent into an integer.
#[doc(hidden)]
pub fn is_validation_multiple<T: ValidationNumber, D: ValidationNumber>(
    value: T,
    divisor: D,
) -> bool {
    if divisor <= D::default() {
        return false;
    }
    let (Some((mut n, e)), Some((mut d, f))) = (value.decimal_parts(), divisor.decimal_parts())
    else {
        return false;
    };
    if d == 0 || n == 0 {
        return d != 0;
    }
    if e < f {
        for _ in e..f {
            if !n.is_multiple_of(10) {
                return false;
            }
            n /= 10;
        }
    } else {
        // Cancel the divisor against the available factors of 10 before
        // testing the remaining integer divisibility. No multiplication can overflow.
        for prime in [2, 5] {
            for _ in f..e {
                if !d.is_multiple_of(prime) {
                    break;
                }
                d /= prime;
            }
        }
    }
    n.is_multiple_of(d)
}

/// The length used by `#[validate(length(...))]` constraints.
///
/// Strings count Unicode scalar values, matching JSON Schema `minLength` and
/// `maxLength`. Collections count entries. A trait keeps aliases and generic
/// model fields consistent with their concrete types.
pub trait ValidationLength {
    /// Return the number of characters or collection entries.
    /// An absent optional value has length zero; generated constraints use
    /// [`Self::validation_len_if_present`] to distinguish it from an empty value.
    fn validation_len(&self) -> usize;

    /// Return the length only when a value is present. Existing custom length
    /// types are present by default; optional wrappers delegate recursively.
    fn validation_len_if_present(&self) -> Option<usize> {
        Some(self.validation_len())
    }
}

impl ValidationLength for str {
    fn validation_len(&self) -> usize {
        self.chars().count()
    }
}

impl ValidationLength for String {
    fn validation_len(&self) -> usize {
        self.as_str().validation_len()
    }
}

impl<T: ValidationLength + ?Sized> ValidationLength for &T {
    fn validation_len(&self) -> usize {
        (**self).validation_len()
    }

    fn validation_len_if_present(&self) -> Option<usize> {
        (**self).validation_len_if_present()
    }
}

impl<T: ValidationLength + ?Sized> ValidationLength for &mut T {
    fn validation_len(&self) -> usize {
        (**self).validation_len()
    }

    fn validation_len_if_present(&self) -> Option<usize> {
        (**self).validation_len_if_present()
    }
}

impl<T: ValidationLength + ?Sized> ValidationLength for Box<T> {
    fn validation_len(&self) -> usize {
        (**self).validation_len()
    }

    fn validation_len_if_present(&self) -> Option<usize> {
        (**self).validation_len_if_present()
    }
}

impl<T: ValidationLength + ?Sized> ValidationLength for std::sync::Arc<T> {
    fn validation_len(&self) -> usize {
        (**self).validation_len()
    }

    fn validation_len_if_present(&self) -> Option<usize> {
        (**self).validation_len_if_present()
    }
}

impl<T: ValidationLength + ?Sized> ValidationLength for std::rc::Rc<T> {
    fn validation_len(&self) -> usize {
        (**self).validation_len()
    }

    fn validation_len_if_present(&self) -> Option<usize> {
        (**self).validation_len_if_present()
    }
}

impl<T: ValidationLength + ToOwned + ?Sized> ValidationLength for std::borrow::Cow<'_, T> {
    fn validation_len(&self) -> usize {
        self.as_ref().validation_len()
    }

    fn validation_len_if_present(&self) -> Option<usize> {
        self.as_ref().validation_len_if_present()
    }
}

impl<T: ValidationLength> ValidationLength for Option<T> {
    fn validation_len(&self) -> usize {
        self.validation_len_if_present().unwrap_or_default()
    }

    fn validation_len_if_present(&self) -> Option<usize> {
        self.as_ref()
            .and_then(ValidationLength::validation_len_if_present)
    }
}

impl<T> ValidationLength for [T] {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<T, const N: usize> ValidationLength for [T; N] {
    fn validation_len(&self) -> usize {
        N
    }
}

impl<T> ValidationLength for Vec<T> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<T> ValidationLength for std::collections::VecDeque<T> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<T> ValidationLength for std::collections::LinkedList<T> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<T> ValidationLength for std::collections::BinaryHeap<T> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<T> ValidationLength for std::collections::BTreeSet<T> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<K, V> ValidationLength for std::collections::BTreeMap<K, V> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<T, S> ValidationLength for std::collections::HashSet<T, S> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

impl<K, V, S> ValidationLength for std::collections::HashMap<K, V, S> {
    fn validation_len(&self) -> usize {
        self.len()
    }
}

/// Text supplied to the built-in email, URL, phone, regex and substring rules.
///
/// `None` means an optional value is absent and should not be validated. Empty
/// strings remain present. Custom string types can expose their borrowed text
/// without allocating or converting through JSON.
pub trait ValidationText {
    /// Borrow the present text for validation.
    fn validation_text(&self) -> Option<&str>;
}

impl ValidationText for str {
    fn validation_text(&self) -> Option<&str> {
        Some(self)
    }
}

impl ValidationText for String {
    fn validation_text(&self) -> Option<&str> {
        Some(self.as_str())
    }
}

impl<T: ValidationText> ValidationText for Option<T> {
    fn validation_text(&self) -> Option<&str> {
        self.as_ref().and_then(ValidationText::validation_text)
    }
}

impl<T: ValidationText + ?Sized> ValidationText for &T {
    fn validation_text(&self) -> Option<&str> {
        (**self).validation_text()
    }
}

impl<T: ValidationText + ?Sized> ValidationText for &mut T {
    fn validation_text(&self) -> Option<&str> {
        (**self).validation_text()
    }
}

impl<T: ValidationText + ?Sized> ValidationText for Box<T> {
    fn validation_text(&self) -> Option<&str> {
        (**self).validation_text()
    }
}

impl<T: ValidationText + ?Sized> ValidationText for std::sync::Arc<T> {
    fn validation_text(&self) -> Option<&str> {
        (**self).validation_text()
    }
}

impl<T: ValidationText + ?Sized> ValidationText for std::rc::Rc<T> {
    fn validation_text(&self) -> Option<&str> {
        (**self).validation_text()
    }
}

impl<T: ValidationText + ToOwned + ?Sized> ValidationText for std::borrow::Cow<'_, T> {
    fn validation_text(&self) -> Option<&str> {
        self.as_ref().validation_text()
    }
}

/// Validate every element, retaining its position in each error location.
impl<T: Validate> Validate for [T] {
    fn validate(&self) -> Result<(), Box<ValidationErrors>> {
        let mut errors = ValidationErrors::new();
        for (index, item) in self.iter().enumerate() {
            if let Err(mut item_errors) = item.validate() {
                for error in &mut item_errors.errors {
                    // Derived models include the body root. Custom validators
                    // may supply a location relative to the element instead.
                    let has_root = error.loc.first().and_then(LocItem::as_str) == Some("body");
                    error
                        .loc
                        .insert(usize::from(has_root), LocItem::index(index));
                }
                errors.merge(*item_errors);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Box::new(errors))
        }
    }
}

impl<T: Validate> Validate for Vec<T> {
    fn validate(&self) -> Result<(), Box<ValidationErrors>> {
        self.as_slice().validate()
    }
}

impl<T: Validate, const N: usize> Validate for [T; N] {
    fn validate(&self) -> Result<(), Box<ValidationErrors>> {
        self.as_slice().validate()
    }
}

/// JSON object keys are wire path segments. Keep all errors for each key in the
/// value validator's order. Only failing values need storage and sorting.
fn validate_map<'a, K: AsRef<str> + 'a, V: Validate + 'a>(
    entries: impl Iterator<Item = (&'a K, &'a V)>,
) -> Result<(), Box<ValidationErrors>> {
    let mut invalid: Vec<_> = entries
        .filter_map(|(key, value)| value.validate().err().map(|errors| (key.as_ref(), errors)))
        .collect();
    if invalid.is_empty() {
        return Ok(());
    }

    invalid.sort_unstable_by_key(|(key, _)| *key);
    let mut errors = ValidationErrors::new();
    for (key, mut value_errors) in invalid {
        for error in &mut value_errors.errors {
            // Establish an explicit root even for custom, relative errors.
            // Otherwise the literal map key "body" could be stripped as a root
            // by a parent validator or an extractor.
            if error.loc.first().and_then(LocItem::as_str) != Some("body") {
                error.loc.insert(0, LocItem::field("body"));
            }
            error.loc.insert(1, LocItem::field(key));
        }
        errors.merge(*value_errors);
    }
    Err(Box::new(errors))
}

impl<K: AsRef<str>, V: Validate, S> Validate for std::collections::HashMap<K, V, S> {
    fn validate(&self) -> Result<(), Box<ValidationErrors>> {
        validate_map(self.iter())
    }
}

impl<K: AsRef<str>, V: Validate> Validate for std::collections::BTreeMap<K, V> {
    fn validate(&self) -> Result<(), Box<ValidationErrors>> {
        validate_map(self.iter())
    }
}

impl<T: Validate> Validate for Option<T> {
    fn validate(&self) -> Result<(), Box<ValidationErrors>> {
        self.as_ref().map_or(Ok(()), Validate::validate)
    }
}

impl<T: Validate + ?Sized> Validate for Box<T> {
    fn validate(&self) -> Result<(), Box<ValidationErrors>> {
        (**self).validate()
    }
}

/// Check if a string is a valid email address.
///
/// Uses a simple but practical regex that matches most real-world emails
/// without being overly permissive.
///
/// # Examples
///
/// ```
/// use fastapi_core::validation::is_valid_email;
///
/// assert!(is_valid_email("user@example.com"));
/// assert!(is_valid_email("user.name+tag@sub.domain.org"));
/// assert!(!is_valid_email("invalid"));
/// assert!(!is_valid_email("@domain.com"));
/// assert!(!is_valid_email("user@"));
/// ```
#[must_use]
pub fn is_valid_email(value: &str) -> bool {
    // Simple but practical email validation
    // Must have exactly one @, non-empty local and domain parts
    let parts: Vec<&str> = value.split('@').collect();
    if parts.len() != 2 {
        return false;
    }

    let local = parts[0];
    let domain = parts[1];

    // Local part must be non-empty and not start/end with dot
    if local.is_empty() || local.starts_with('.') || local.ends_with('.') {
        return false;
    }

    // Domain must have at least one dot and valid characters
    if domain.is_empty() || !domain.contains('.') {
        return false;
    }

    // Check domain format (no leading/trailing dots, no consecutive dots)
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return false;
    }

    // Check for valid characters in local part
    for c in local.chars() {
        if !c.is_alphanumeric() && !".!#$%&'*+/=?^_`{|}~-".contains(c) {
            return false;
        }
    }

    // Check for valid characters in domain
    for c in domain.chars() {
        if !c.is_alphanumeric() && c != '.' && c != '-' {
            return false;
        }
    }

    // Domain parts must not start or end with hyphen
    for part in domain.split('.') {
        if part.is_empty() || part.starts_with('-') || part.ends_with('-') {
            return false;
        }
    }

    true
}

/// Check if a string is a valid URL.
///
/// Validates that the string starts with http:// or https:// and has
/// a valid domain structure.
///
/// # Examples
///
/// ```
/// use fastapi_core::validation::is_valid_url;
///
/// assert!(is_valid_url("https://example.com"));
/// assert!(is_valid_url("http://sub.domain.org/path?query=value"));
/// assert!(!is_valid_url("not-a-url"));
/// assert!(!is_valid_url("ftp://example.com")); // Only http/https
/// ```
#[must_use]
pub fn is_valid_url(value: &str) -> bool {
    // Must start with http:// or https://
    let rest = if let Some(rest) = value.strip_prefix("https://") {
        rest
    } else if let Some(rest) = value.strip_prefix("http://") {
        rest
    } else {
        return false;
    };

    // Must have something after the protocol
    if rest.is_empty() {
        return false;
    }

    // Extract the host part (before any path, query, or fragment)
    let host = rest
        .split('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");

    // Remove port if present
    let host = host.split(':').next().unwrap_or("");

    // Host must be non-empty
    if host.is_empty() {
        return false;
    }

    // Check for valid hostname characters
    for c in host.chars() {
        if !c.is_alphanumeric() && c != '.' && c != '-' {
            return false;
        }
    }

    // Must have at least one dot (or be localhost)
    host == "localhost" || host.contains('.')
}

/// Check if a string matches a regex pattern.
///
/// Uses Rust `regex` syntax, including Unicode character classes. Invalid
/// patterns return false. This dynamic helper compiles on each call. The
/// validation derive caches each field's literal pattern for repeated use.
///
/// # Examples
///
/// ```
/// use fastapi_core::validation::matches_pattern;
///
/// // Simple exact match patterns (no regex features)
/// assert!(matches_pattern("hello", r"^hello$"));
/// assert!(!matches_pattern("world", r"^hello$"));
/// assert!(matches_pattern("anything", "")); // Empty pattern matches all
/// ```
#[must_use]
pub fn matches_pattern(value: &str, pattern: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|regex| regex.is_match(value))
}

/// Compiled pattern used by the validation derive.
#[doc(hidden)]
pub use regex::Regex as ValidationRegex;

/// Check if a string is a "reasonably formatted" phone number.
///
/// This is not a full E.164 validator. It is tuned to catch obvious bad input
/// while allowing common human formats (spaces, parens, hyphens, dots).
#[must_use]
pub fn is_valid_phone(value: &str) -> bool {
    let s = value.trim();
    if s.is_empty() {
        return false;
    }

    // '+' is allowed only at the beginning (and at most once).
    if let Some(pos) = s.find('+') {
        if pos != 0 {
            return false;
        }
        if s[1..].contains('+') {
            return false;
        }
    }

    // Can't start or end with a separator (unless starting with '+').
    let first = s.chars().next().unwrap();
    if first != '+' && matches!(first, '-' | '.' | ' ') {
        return false;
    }
    let last = s.chars().last().unwrap();
    if matches!(last, '-' | '.' | ' ') {
        return false;
    }

    let mut digits = 0usize;
    let mut open_parens = 0usize;
    let mut last_sep: Option<char> = None; // only tracks '-' and '.'
    let mut paren_digit_count: usize = 0; // digits since last '('

    for (i, c) in s.chars().enumerate() {
        match c {
            '0'..='9' => {
                digits += 1;
                if open_parens > 0 {
                    paren_digit_count += 1;
                }
                last_sep = None;
            }
            '+' => {
                if i != 0 {
                    return false;
                }
                last_sep = None;
            }
            ' ' => {
                // Multiple spaces are allowed.
                last_sep = None;
            }
            '-' | '.' => {
                // No consecutive '-' or '.' (including mixed like "-.").
                if let Some(prev) = last_sep
                    && matches!(prev, '-' | '.')
                {
                    return false;
                }
                last_sep = Some(c);
            }
            '(' => {
                open_parens += 1;
                paren_digit_count = 0;
                last_sep = None;
            }
            ')' => {
                if open_parens == 0 {
                    return false;
                }
                // Disallow empty parentheses, e.g. "()".
                if paren_digit_count == 0 {
                    return false;
                }
                open_parens -= 1;
                last_sep = None;
            }
            _ => return false, // letters or other punctuation
        }
    }

    if open_parens != 0 {
        return false;
    }

    // Practical minimum length: 10 digits.
    digits >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_order_preserves_wide_integer_boundaries_and_signs() {
        use std::cmp::Ordering::{Equal, Greater, Less};

        fn number<T: ValidationNumber>(value: T) -> ValidationNumberParts {
            ValidationNumberParts::from_number(value).unwrap()
        }

        assert_eq!(
            number(9_007_199_254_740_993u64).compare(number(9_007_199_254_740_992u64)),
            Greater
        );
        assert_eq!(number(u128::MAX - 1).compare(number(u128::MAX)), Less);
        assert_eq!(number(i128::MIN).compare(number(i128::MIN + 1)), Less);
        assert_eq!(number(i128::MAX).compare(number(u128::MAX)), Less);
        assert_eq!(number(-1i128).compare(number(u128::MAX)), Less);
        assert_eq!(number(0u128).compare(number(-0.0f64)), Equal);
        assert_eq!(
            number(u64::MAX).compare(number(u128::from(u64::MAX))),
            Equal
        );
    }

    #[test]
    fn numeric_order_handles_exponents_without_overflow_or_truncation() {
        use std::cmp::Ordering::{Equal, Greater, Less};

        let decimal = ValidationNumberParts::from_decimal_parts;
        let largest = ValidationNumberParts::from_number(u128::MAX).unwrap();
        assert_eq!(decimal(false, 9, 38).compare(largest), Greater);
        assert_eq!(largest.compare(decimal(false, 3, 38)), Greater);
        assert_eq!(decimal(false, 3, 38).compare(largest), Less);
        assert_eq!(
            decimal(false, 31, 37).compare(decimal(false, 3100, 35)),
            Equal
        );
        assert_eq!(
            decimal(false, 1, i32::MAX).compare(decimal(false, u128::MAX, 0)),
            Greater
        );
        assert_eq!(
            decimal(false, 1, i32::MIN).compare(decimal(false, 1, -324)),
            Less
        );
        assert_eq!(
            decimal(true, 1, -324).compare(decimal(true, 1, -323)),
            Greater
        );
    }

    #[test]
    fn numeric_order_uses_each_floats_json_decimal_precision() {
        use std::cmp::Ordering::{Equal, Greater, Less};

        let single = ValidationNumberParts::from_number(0.1f32).unwrap();
        let double = ValidationNumberParts::from_number(0.1f64).unwrap();
        assert_eq!(single.compare(double), Equal);
        let smallest = ValidationNumberParts::from_number(f64::from_bits(1)).unwrap();
        let zero = ValidationNumberParts::from_number(0.0f64).unwrap();
        assert_eq!(smallest.compare(zero), Greater);
        assert_eq!(
            smallest.compare(ValidationNumberParts::from_number(f64::MIN_POSITIVE).unwrap()),
            Less
        );
        let wide_integer = ValidationNumberParts::from_number(9_007_199_254_740_993u64).unwrap();
        let rounded_float = ValidationNumberParts::from_number(9_007_199_254_740_992.0f64).unwrap();
        assert_eq!(wide_integer.compare(rounded_float), Greater);
    }

    #[test]
    fn non_finite_range_inputs_have_no_numeric_parts() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(ValidationNumberParts::from_number(value).is_none());
        }
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(ValidationNumberParts::from_number(value).is_none());
        }
    }

    #[test]
    fn collection_validation_preserves_relative_errors_and_array_positions() {
        struct Invalid;
        impl Validate for Invalid {
            fn validate(&self) -> Result<(), Box<ValidationErrors>> {
                let error = crate::error::ValidationError::value_error(
                    vec![LocItem::field("name")],
                    "missing name",
                );
                Err(Box::new(ValidationErrors::single(error)))
            }
        }

        let values = [None, Some(Box::new(Invalid))];
        let errors = values.validate().unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors.errors[0].loc,
            [LocItem::index(1), LocItem::field("name")]
        );
        let empty: [Invalid; 0] = [];
        assert!(empty.validate().is_ok());
    }

    #[test]
    fn map_validation_preserves_literal_body_key_before_a_relative_error() {
        struct Relative;
        impl Validate for Relative {
            fn validate(&self) -> Result<(), Box<ValidationErrors>> {
                Err(Box::new(ValidationErrors::single(
                    crate::error::ValidationError::value_error(vec![LocItem::field("name")], "bad"),
                )))
            }
        }

        let map = std::collections::BTreeMap::from([("body", Relative)]);
        let errors = map.validate().unwrap_err();
        assert_eq!(
            errors.errors[0].loc,
            [
                LocItem::field("body"),
                LocItem::field("body"),
                LocItem::field("name")
            ]
        );
    }

    #[test]
    fn test_valid_emails() {
        assert!(is_valid_email("user@example.com"));
        assert!(is_valid_email("user.name@example.com"));
        assert!(is_valid_email("user+tag@example.com"));
        assert!(is_valid_email("user@sub.domain.org"));
    }

    #[test]
    fn test_invalid_emails() {
        assert!(!is_valid_email(""));
        assert!(!is_valid_email("invalid"));
        assert!(!is_valid_email("@domain.com"));
        assert!(!is_valid_email("user@"));
        assert!(!is_valid_email("user@@domain.com"));
        assert!(!is_valid_email(".user@domain.com"));
        assert!(!is_valid_email("user.@domain.com"));
        assert!(!is_valid_email("user@.domain.com"));
        assert!(!is_valid_email("user@domain.com."));
        assert!(!is_valid_email("user@domain..com"));
    }

    #[test]
    fn test_valid_urls() {
        assert!(is_valid_url("https://example.com"));
        assert!(is_valid_url("http://example.com"));
        assert!(is_valid_url("https://sub.domain.org"));
        assert!(is_valid_url("https://example.com/path"));
        assert!(is_valid_url("https://example.com/path?query=value"));
        assert!(is_valid_url("https://example.com:8080"));
        assert!(is_valid_url("http://localhost"));
    }

    #[test]
    fn test_invalid_urls() {
        assert!(!is_valid_url(""));
        assert!(!is_valid_url("not-a-url"));
        assert!(!is_valid_url("ftp://example.com"));
        assert!(!is_valid_url("https://"));
        assert!(!is_valid_url("http://"));
    }

    #[test]
    fn test_simple_patterns() {
        assert!(matches_pattern("hello", "^hello$"));
        assert!(matches_pattern("test", "^test$"));
        assert!(!matches_pattern("hello", "^world$"));
        assert!(matches_pattern("abc", "abc"));
    }
}
