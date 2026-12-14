//! Comprehensive integration tests for the `#[derive(Validate)]` macro.
//!
//! Tests all supported validators:
//! - length(min, max) - String/Vec length bounds
//! - range(gt, ge, lt, le) - Numeric range bounds
//! - email - Email format validation
//! - url - URL format validation
//! - regex - Regex pattern matching
//! - custom - Custom validation function
//! - nested - Nested struct validation
//! - multiple_of - Divisibility check

// Allow clippy lints that arise from derive macro generated code or test conventions
#![allow(dead_code)]
#![allow(clippy::similar_names)]
#![allow(clippy::trivially_copy_pass_by_ref)]
#![allow(clippy::ref_option_ref)]
#![allow(clippy::ref_option)]
#![allow(clippy::modulo_one)]

use fastapi_core::error::LocItem;
use fastapi_macros::Validate;

// ============================================================================
// LENGTH VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct LengthMinTest {
    #[validate(length(min = 3))]
    value: String,
}

#[test]
fn test_length_min_valid() {
    let valid = LengthMinTest {
        value: "abc".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_length_min_invalid() {
    let invalid = LengthMinTest {
        value: "ab".to_string(),
    };
    let result = invalid.validate();
    assert!(result.is_err());
    let errors = result.unwrap_err();
    assert_eq!(errors.len(), 1);
}

#[derive(Validate)]
struct LengthMaxTest {
    #[validate(length(max = 5))]
    value: String,
}

#[test]
fn test_length_max_valid() {
    let valid = LengthMaxTest {
        value: "hello".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_length_max_invalid() {
    let invalid = LengthMaxTest {
        value: "toolong".to_string(),
    };
    let result = invalid.validate();
    assert!(result.is_err());
}

#[derive(Validate)]
struct LengthRangeTest {
    #[validate(length(min = 2, max = 5))]
    value: String,
}

#[test]
fn test_length_range_valid() {
    let valid = LengthRangeTest {
        value: "abc".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_length_range_too_short() {
    let invalid = LengthRangeTest {
        value: "a".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_length_range_too_long() {
    let invalid = LengthRangeTest {
        value: "toolong".to_string(),
    };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// RANGE VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct RangeGeTest {
    #[validate(range(ge = 0))]
    value: i32,
}

#[test]
fn test_range_ge_valid() {
    let valid = RangeGeTest { value: 0 };
    assert!(valid.validate().is_ok());

    let also_valid = RangeGeTest { value: 100 };
    assert!(also_valid.validate().is_ok());
}

#[test]
fn test_range_ge_invalid() {
    let invalid = RangeGeTest { value: -1 };
    assert!(invalid.validate().is_err());
}

#[derive(Validate)]
struct RangeLeTest {
    #[validate(range(le = 100))]
    value: i32,
}

#[test]
fn test_range_le_valid() {
    let valid = RangeLeTest { value: 100 };
    assert!(valid.validate().is_ok());

    let also_valid = RangeLeTest { value: 0 };
    assert!(also_valid.validate().is_ok());
}

#[test]
fn test_range_le_invalid() {
    let invalid = RangeLeTest { value: 101 };
    assert!(invalid.validate().is_err());
}

#[derive(Validate)]
struct RangeGtTest {
    #[validate(range(gt = 0))]
    value: i32,
}

#[test]
fn test_range_gt_valid() {
    let valid = RangeGtTest { value: 1 };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_range_gt_boundary_invalid() {
    // gt = 0 means value must be > 0, so 0 is invalid
    let invalid = RangeGtTest { value: 0 };
    assert!(invalid.validate().is_err());
}

#[derive(Validate)]
struct RangeLtTest {
    #[validate(range(lt = 100))]
    value: i32,
}

#[test]
fn test_range_lt_valid() {
    let valid = RangeLtTest { value: 99 };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_range_lt_boundary_invalid() {
    // lt = 100 means value must be < 100, so 100 is invalid
    let invalid = RangeLtTest { value: 100 };
    assert!(invalid.validate().is_err());
}

#[derive(Validate)]
struct RangeFullTest {
    #[validate(range(ge = 0, le = 100))]
    value: i32,
}

#[test]
fn test_range_full_valid() {
    let valid_min = RangeFullTest { value: 0 };
    assert!(valid_min.validate().is_ok());

    let valid_max = RangeFullTest { value: 100 };
    assert!(valid_max.validate().is_ok());

    let valid_mid = RangeFullTest { value: 50 };
    assert!(valid_mid.validate().is_ok());
}

#[test]
fn test_range_full_invalid() {
    let below = RangeFullTest { value: -1 };
    assert!(below.validate().is_err());

    let above = RangeFullTest { value: 101 };
    assert!(above.validate().is_err());
}

// Float range test
#[derive(Validate)]
struct RangeFloatTest {
    #[validate(range(ge = 0.0, le = 1.0))]
    value: f64,
}

#[test]
fn test_range_float_valid() {
    let valid = RangeFloatTest { value: 0.5 };
    assert!(valid.validate().is_ok());

    let valid_min = RangeFloatTest { value: 0.0 };
    assert!(valid_min.validate().is_ok());

    let valid_max = RangeFloatTest { value: 1.0 };
    assert!(valid_max.validate().is_ok());
}

#[test]
fn test_range_float_invalid() {
    let invalid = RangeFloatTest { value: 1.1 };
    assert!(invalid.validate().is_err());
}

#[test]
fn integer_ranges_distinguish_adjacent_values_above_binary64_precision() {
    #[derive(Validate)]
    struct Inclusive {
        #[validate(range(ge = 9007199254740993, le = 9007199254740995))]
        value: u64,
    }

    for value in [
        9_007_199_254_740_993,
        9_007_199_254_740_994,
        9_007_199_254_740_995,
    ] {
        assert!(Inclusive { value }.validate().is_ok(), "{value}");
    }
    for value in [9_007_199_254_740_992, 9_007_199_254_740_996] {
        assert!(Inclusive { value }.validate().is_err(), "{value}");
    }

    #[derive(Validate)]
    struct Exclusive {
        #[validate(range(gt = 9007199254740992, lt = 9007199254740994))]
        value: u64,
    }

    assert!(
        Exclusive {
            value: 9_007_199_254_740_993
        }
        .validate()
        .is_ok()
    );
    for value in [9_007_199_254_740_992, 9_007_199_254_740_994] {
        assert!(Exclusive { value }.validate().is_err(), "{value}");
    }
}

#[test]
fn negative_ranges_distinguish_adjacent_values_and_retain_exact_error_bounds() {
    #[derive(Validate)]
    struct Signed {
        #[validate(range(ge = -9007199254740995, le = -9007199254740993))]
        value: i64,
    }

    for value in [
        -9_007_199_254_740_995,
        -9_007_199_254_740_994,
        -9_007_199_254_740_993,
    ] {
        assert!(Signed { value }.validate().is_ok(), "{value}");
    }
    let errors = Signed {
        value: -9_007_199_254_740_996,
    }
    .validate()
    .unwrap_err();
    assert_eq!(errors.errors.len(), 1);
    assert!(errors.errors[0].msg.contains("-9007199254740995"));
    assert!(
        Signed {
            value: -9_007_199_254_740_992
        }
        .validate()
        .is_err()
    );
}

#[test]
fn full_width_range_literals_and_error_inputs_remain_exact() {
    #[derive(Validate)]
    struct Unsigned {
        #[validate(range(
            gt = 340282366920938463463374607431768211452u128,
            le = 340282366920938463463374607431768211454u128
        ))]
        value: u128,
    }

    assert!(
        Unsigned {
            value: u128::MAX - 2
        }
        .validate()
        .is_ok()
    );
    assert!(
        Unsigned {
            value: u128::MAX - 1
        }
        .validate()
        .is_ok()
    );
    assert!(
        Unsigned {
            value: u128::MAX - 3
        }
        .validate()
        .is_err()
    );
    let error = Unsigned { value: u128::MAX }.validate().unwrap_err();
    assert!(
        error.errors[0]
            .msg
            .contains("340282366920938463463374607431768211454")
    );
    assert_eq!(
        error.errors[0].input.as_ref().unwrap().to_string(),
        u128::MAX.to_string()
    );

    #[derive(Validate)]
    struct Signed {
        #[validate(range(
            ge = -170141183460469231731687303715884105728i128,
            lt = -170141183460469231731687303715884105726i128
        ))]
        value: i128,
    }

    assert!(Signed { value: i128::MIN }.validate().is_ok());
    assert!(
        Signed {
            value: i128::MIN + 1
        }
        .validate()
        .is_ok()
    );
    assert!(
        Signed {
            value: i128::MIN + 2
        }
        .validate()
        .is_err()
    );
    assert!(Signed { value: i128::MAX }.validate().is_err());
}

#[test]
fn fractional_ranges_use_source_float_precision_and_reject_non_finite_values() {
    #[derive(Validate)]
    struct Single {
        #[validate(range(ge = 0.1f32, le = 0.1))]
        value: f32,
    }

    assert!(Single { value: 0.1 }.validate().is_ok());
    assert!(
        Single {
            value: f32::from_bits(0.1f32.to_bits() - 1)
        }
        .validate()
        .is_err()
    );
    assert!(
        Single {
            value: f32::from_bits(0.1f32.to_bits() + 1)
        }
        .validate()
        .is_err()
    );
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let errors = Single { value }.validate().unwrap_err();
        assert_eq!(errors.errors.len(), 1);
        assert!(errors.errors[0].msg.contains("finite number"));
    }

    #[derive(Validate)]
    struct FractionalInteger {
        #[validate(range(gt = -1.5, lt = 1.5))]
        value: i128,
    }
    for value in [-1, 0, 1] {
        assert!(FractionalInteger { value }.validate().is_ok());
    }
    for value in [-2, 2] {
        assert!(FractionalInteger { value }.validate().is_err());
    }
}

#[test]
fn generic_and_optional_numeric_fields_use_concrete_numeric_types() {
    #[derive(Validate)]
    struct Generic<T> {
        #[validate(range(ge = 0, le = 10))]
        value: T,
    }
    type Count = u128;
    assert!(Generic::<Count> { value: 10 }.validate().is_ok());
    assert!(Generic::<Count> { value: 11 }.validate().is_err());
    assert!(Generic { value: 0.1f32 }.validate().is_ok());
    assert!(Generic { value: f64::NAN }.validate().is_err());

    #[derive(Validate)]
    struct Optional {
        #[validate(range(ge = 9007199254740993))]
        value: Option<u64>,
    }
    assert!(Optional { value: None }.validate().is_ok());
    assert!(
        Optional {
            value: Some(9_007_199_254_740_993)
        }
        .validate()
        .is_ok()
    );
    assert!(
        Optional {
            value: Some(9_007_199_254_740_992)
        }
        .validate()
        .is_err()
    );
}

// ============================================================================
// EMAIL VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct EmailTest {
    #[validate(email)]
    value: String,
}

#[test]
fn test_email_valid() {
    let valid = EmailTest {
        value: "user@example.com".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_email_valid_subdomain() {
    let valid = EmailTest {
        value: "user@mail.example.com".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_email_invalid_no_at() {
    let invalid = EmailTest {
        value: "userexample.com".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_email_invalid_no_domain() {
    let invalid = EmailTest {
        value: "user@".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_email_invalid_no_user() {
    let invalid = EmailTest {
        value: "@example.com".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_email_invalid_no_dot() {
    let invalid = EmailTest {
        value: "user@examplecom".to_string(),
    };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// URL VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct UrlTest {
    #[validate(url)]
    value: String,
}

#[test]
fn test_url_valid_https() {
    let valid = UrlTest {
        value: "https://example.com".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_url_valid_http() {
    let valid = UrlTest {
        value: "http://example.com".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_url_invalid_no_protocol() {
    let invalid = UrlTest {
        value: "example.com".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_url_invalid_wrong_protocol() {
    let invalid = UrlTest {
        value: "ftp://example.com".to_string(),
    };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// REGEX VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct RegexTest {
    #[validate(regex = "^[a-z]+$")]
    value: String,
}

#[test]
fn test_regex_valid() {
    let valid = RegexTest {
        value: "abc".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_regex_invalid_uppercase() {
    let invalid = RegexTest {
        value: "ABC".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_regex_invalid_numbers() {
    let invalid = RegexTest {
        value: "abc123".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn regex_derive_supports_the_same_patterns_as_its_compile_time_check() {
    #[derive(Validate)]
    struct Labels {
        #[validate(regex = r"(?i)^(id|sku)-[0-9]{2,4}$")]
        code: String,
        #[validate(regex = r"^\p{Greek}+\d$")]
        label: Option<String>,
    }

    let mut item = Labels {
        code: "SKU-123".into(),
        label: Some("Ω٣".into()),
    };
    assert!(item.validate().is_ok());
    item.label = None;
    assert!(item.validate().is_ok());
    item.label = Some("A3".into());
    item.code = "SKU-1".into();
    assert_eq!(item.validate().unwrap_err().len(), 2);
}

#[derive(Validate)]
struct RegexPhoneTest {
    #[validate(regex = r"^\d{3}-\d{3}-\d{4}$")]
    phone: String,
}

#[test]
fn test_regex_phone_valid() {
    let valid = RegexPhoneTest {
        phone: "123-456-7890".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_regex_phone_invalid() {
    let invalid = RegexPhoneTest {
        phone: "1234567890".to_string(),
    };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// MULTIPLE_OF VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct MultipleOfTest {
    #[validate(multiple_of = 5)]
    value: i32,
}

#[test]
fn test_multiple_of_valid() {
    let valid = MultipleOfTest { value: 10 };
    assert!(valid.validate().is_ok());

    let valid_zero = MultipleOfTest { value: 0 };
    assert!(valid_zero.validate().is_ok());

    let valid_negative = MultipleOfTest { value: -15 };
    assert!(valid_negative.validate().is_ok());
}

#[test]
fn test_multiple_of_invalid() {
    let invalid = MultipleOfTest { value: 7 };
    assert!(invalid.validate().is_err());
}

#[test]
fn decimal_multiples_match_decimal_json_values_at_the_field_precision() {
    #[derive(Validate)]
    struct Generic<T> {
        #[validate(multiple_of = 2)]
        value: Option<T>,
    }
    assert!(Generic { value: Some(6u64) }.validate().is_ok());
    assert!(
        Generic {
            value: Some(5.5f32)
        }
        .validate()
        .is_err()
    );
    #[derive(Validate)]
    struct Prices {
        #[validate(multiple_of = 0.1)]
        price: Option<f64>,
        #[validate(multiple_of = 0.1f32)]
        single: f32,
        #[validate(multiple_of = 2.5)]
        whole: i64,
    }
    let mut prices = Prices {
        price: None,
        single: -0.3,
        whole: 5,
    };
    assert!(prices.validate().is_ok());
    prices.price = Some(0.3);
    assert!(prices.validate().is_ok());
    for invalid in [0.3f64.next_up(), 1e-300, f64::NAN, f64::INFINITY] {
        prices.price = Some(invalid);
        assert!(prices.validate().is_err(), "{invalid}");
    }
    prices.price = Some(-0.0);
    prices.whole = 6;
    assert!(prices.validate().is_err());
}

#[test]
fn multiple_of_keeps_large_integers_exact_and_checks_expression_divisors_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    fn divisor() -> i64 {
        CALLS.fetch_add(1, Ordering::Relaxed);
        0
    }
    const NEGATIVE: i64 = -1;
    #[derive(Validate)]
    struct Amount {
        #[validate(multiple_of = 18446744073709551617)]
        count: u128,
        #[validate(multiple_of = divisor())]
        dynamic: Option<i64>,
        #[validate(multiple_of = NEGATIVE)]
        invalid_divisor: Option<i64>,
    }
    let mut amount = Amount {
        count: 18446744073709551617,
        dynamic: None,
        invalid_divisor: None,
    };
    assert!(amount.validate().is_ok());
    amount.count = u128::MAX - 1;
    assert!(amount.validate().is_err());
    assert_eq!(CALLS.load(Ordering::Relaxed), 0);
    amount.dynamic = Some(i64::MIN);
    amount.invalid_divisor = Some(i64::MIN);
    assert!(amount.validate().is_err());
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
}

// ============================================================================
// NESTED VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct Inner {
    #[validate(length(min = 1))]
    name: String,
}

#[derive(Validate)]
struct Outer {
    #[validate(nested)]
    inner: Inner,
}

#[test]
fn test_nested_valid() {
    let valid = Outer {
        inner: Inner {
            name: "valid".to_string(),
        },
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_nested_invalid() {
    let invalid = Outer {
        inner: Inner {
            name: String::new(),
        },
    };
    let result = invalid.validate();
    assert!(result.is_err());
}

// ============================================================================
// CUSTOM VALIDATOR TESTS
// ============================================================================

fn validate_even(value: &i32) -> Result<(), String> {
    if value % 2 == 0 {
        Ok(())
    } else {
        Err("Value must be even".to_string())
    }
}

#[derive(Validate)]
struct CustomValidatorTest {
    #[validate(custom = validate_even)]
    value: i32,
}

#[test]
fn test_custom_validator_valid() {
    let valid = CustomValidatorTest { value: 4 };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_custom_validator_invalid() {
    let invalid = CustomValidatorTest { value: 3 };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// MULTIPLE VALIDATORS ON SAME FIELD
// ============================================================================

#[derive(Validate)]
struct MultipleValidators {
    #[validate(length(min = 5, max = 10))]
    username: String,
    #[validate(range(ge = 18, le = 150))]
    age: i32,
}

#[test]
fn test_multiple_validators_all_valid() {
    let valid = MultipleValidators {
        username: "hello".to_string(),
        age: 25,
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_multiple_validators_one_invalid() {
    let invalid = MultipleValidators {
        username: "hi".to_string(), // too short
        age: 25,
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_multiple_validators_both_invalid() {
    let invalid = MultipleValidators {
        username: "hi".to_string(), // too short
        age: 10,                    // too young
    };
    let result = invalid.validate();
    assert!(result.is_err());
    // Should have 2 errors
    let errors = result.unwrap_err();
    assert_eq!(errors.len(), 2);
}

// ============================================================================
// COLLECTION VALIDATION TESTS
// ============================================================================

#[derive(Validate)]
struct VecLengthTest {
    #[validate(length(min = 1, max = 5))]
    items: Vec<String>,
}

#[test]
fn test_vec_length_valid() {
    let valid = VecLengthTest {
        items: vec!["one".to_string(), "two".to_string()],
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_vec_length_empty_invalid() {
    let invalid = VecLengthTest { items: vec![] };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_vec_length_too_many_invalid() {
    let invalid = VecLengthTest {
        items: vec![
            "1".to_string(),
            "2".to_string(),
            "3".to_string(),
            "4".to_string(),
            "5".to_string(),
            "6".to_string(),
        ],
    };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// NO VALIDATION ATTRIBUTES TEST
// ============================================================================

#[derive(Validate)]
#[allow(dead_code)]
struct NoValidation {
    name: String,
    age: i32,
}

#[test]
fn test_no_validation_always_valid() {
    let valid = NoValidation {
        name: String::new(), // Even empty is valid - no constraints
        age: -1,             // Even negative is valid - no constraints
    };
    assert!(valid.validate().is_ok());
}

// ============================================================================
// ERROR LOCATION TESTS
// ============================================================================

#[test]
fn test_error_contains_field_name() {
    let invalid = LengthMinTest {
        value: "ab".to_string(),
    };
    let result = invalid.validate();
    assert!(result.is_err());

    let errors = result.unwrap_err();
    // Check that error location includes "value" field
    let error = &errors.errors[0];
    let loc_str = format!("{:?}", error.loc);
    assert!(
        loc_str.contains("value"),
        "Error should reference 'value' field"
    );
}

// ============================================================================
// LENGTH EDGE CASES
// ============================================================================

#[derive(Validate)]
struct LengthZeroMinTest {
    #[validate(length(min = 0))]
    value: String,
}

#[test]
fn test_length_min_zero_allows_empty() {
    // min = 0 means empty string is valid
    let valid = LengthZeroMinTest {
        value: String::new(),
    };
    assert!(valid.validate().is_ok());
}

#[derive(Validate)]
struct LengthOneMinTest {
    #[validate(length(min = 1))]
    value: String,
}

#[test]
fn test_length_min_one_boundary() {
    // Exactly 1 character should pass
    let valid = LengthOneMinTest {
        value: "x".to_string(),
    };
    assert!(valid.validate().is_ok());

    // Empty string should fail
    let invalid = LengthOneMinTest {
        value: String::new(),
    };
    assert!(invalid.validate().is_err());
}

#[derive(Validate)]
struct LengthExactBoundary {
    #[validate(length(min = 3, max = 3))]
    value: String,
}

#[test]
fn test_length_exact_match() {
    // Exactly 3 characters should pass
    let valid = LengthExactBoundary {
        value: "abc".to_string(),
    };
    assert!(valid.validate().is_ok());

    // 2 characters should fail
    let too_short = LengthExactBoundary {
        value: "ab".to_string(),
    };
    assert!(too_short.validate().is_err());

    // 4 characters should fail
    let too_long = LengthExactBoundary {
        value: "abcd".to_string(),
    };
    assert!(too_long.validate().is_err());
}

// ============================================================================
// NUMERIC BOUNDARY VALUE TESTS
// ============================================================================

#[derive(Validate)]
struct NumericBoundaryTest {
    #[validate(range(ge = -128, le = 127))]
    value: i8,
}

#[test]
fn test_numeric_i8_full_range() {
    // Minimum i8 value
    let min_val = NumericBoundaryTest { value: -128 };
    assert!(min_val.validate().is_ok());

    // Maximum i8 value
    let max_val = NumericBoundaryTest { value: 127 };
    assert!(max_val.validate().is_ok());

    // Middle value
    let mid = NumericBoundaryTest { value: 0 };
    assert!(mid.validate().is_ok());
}

#[derive(Validate)]
struct ExclusiveRangeTest {
    #[validate(range(gt = 0, lt = 100))]
    value: i32,
}

#[test]
fn test_exclusive_range_boundaries() {
    // Exactly at boundaries should fail (exclusive)
    let at_lower = ExclusiveRangeTest { value: 0 };
    assert!(at_lower.validate().is_err());

    let at_upper = ExclusiveRangeTest { value: 100 };
    assert!(at_upper.validate().is_err());

    // Just inside boundaries should pass
    let just_above_lower = ExclusiveRangeTest { value: 1 };
    assert!(just_above_lower.validate().is_ok());

    let just_below_upper = ExclusiveRangeTest { value: 99 };
    assert!(just_below_upper.validate().is_ok());
}

#[derive(Validate)]
struct MixedInclusiveExclusiveTest {
    #[validate(range(ge = 0, lt = 100))]
    value: i32,
}

#[test]
fn test_mixed_inclusive_exclusive_range() {
    // At inclusive lower bound should pass
    let at_lower = MixedInclusiveExclusiveTest { value: 0 };
    assert!(at_lower.validate().is_ok());

    // At exclusive upper bound should fail
    let at_upper = MixedInclusiveExclusiveTest { value: 100 };
    assert!(at_upper.validate().is_err());

    // Just below upper bound should pass
    let just_below = MixedInclusiveExclusiveTest { value: 99 };
    assert!(just_below.validate().is_ok());
}

// ============================================================================
// FLOAT RANGE EDGE CASES
// ============================================================================

#[derive(Validate)]
struct FloatPrecisionTest {
    #[validate(range(ge = 0.0, le = 1.0))]
    value: f64,
}

#[test]
fn test_float_precision_boundaries() {
    // Exactly at boundaries
    let at_zero = FloatPrecisionTest { value: 0.0 };
    assert!(at_zero.validate().is_ok());

    let at_one = FloatPrecisionTest { value: 1.0 };
    assert!(at_one.validate().is_ok());

    // Very small positive
    let epsilon = FloatPrecisionTest {
        value: f64::EPSILON,
    };
    assert!(epsilon.validate().is_ok());

    // Just barely over 1.0
    let over_one = FloatPrecisionTest {
        value: 1.0 + f64::EPSILON,
    };
    assert!(over_one.validate().is_err());
}

#[derive(Validate)]
struct FloatNegativeTest {
    #[validate(range(ge = -1.0, le = 1.0))]
    value: f64,
}

#[test]
fn test_float_negative_range() {
    // Negative boundary
    let neg_one = FloatNegativeTest { value: -1.0 };
    assert!(neg_one.validate().is_ok());

    // Just below negative boundary
    let below_neg = FloatNegativeTest { value: -1.01 };
    assert!(below_neg.validate().is_err());

    // Zero in the middle
    let zero = FloatNegativeTest { value: 0.0 };
    assert!(zero.validate().is_ok());
}

// ============================================================================
// DEEPLY NESTED VALIDATION
// ============================================================================

#[derive(Validate)]
struct Level3 {
    #[validate(length(min = 1))]
    data: String,
}

#[derive(Validate)]
struct Level2 {
    #[validate(nested)]
    level3: Level3,
}

#[derive(Validate)]
struct Level1 {
    #[validate(nested)]
    level2: Level2,
}

#[test]
fn test_deeply_nested_valid() {
    let valid = Level1 {
        level2: Level2 {
            level3: Level3 {
                data: "valid".to_string(),
            },
        },
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_deeply_nested_invalid() {
    let invalid = Level1 {
        level2: Level2 {
            level3: Level3 {
                data: String::new(),
            },
        },
    };
    let result = invalid.validate();
    assert!(result.is_err());
    // Error location should include full path
    let errors = result.unwrap_err();
    let loc_str = format!("{:?}", errors.errors[0].loc);
    assert!(loc_str.contains("level2"), "Should contain level2 in path");
    assert!(loc_str.contains("level3"), "Should contain level3 in path");
    assert!(loc_str.contains("data"), "Should contain data in path");
}

// ============================================================================
// MULTIPLE ERRORS AGGREGATION
// ============================================================================

#[derive(Validate)]
struct AllFieldsInvalid {
    #[validate(length(min = 5))]
    name: String,
    #[validate(email)]
    email: String,
    #[validate(range(ge = 18))]
    age: i32,
    #[validate(url)]
    website: String,
}

#[test]
fn test_all_fields_invalid_aggregation() {
    let invalid = AllFieldsInvalid {
        name: "ab".to_string(),            // too short
        email: "not-an-email".to_string(), // invalid email
        age: 10,                           // too young
        website: "not-a-url".to_string(),  // invalid url
    };

    let result = invalid.validate();
    assert!(result.is_err());

    let errors = result.unwrap_err();
    // Should have 4 errors, one for each field
    assert_eq!(errors.len(), 4, "Should have 4 validation errors");

    // Check that all field names appear in the errors
    let all_locs: Vec<String> = errors
        .errors
        .iter()
        .map(|e| format!("{:?}", e.loc))
        .collect();
    let combined = all_locs.join(" ");
    assert!(combined.contains("name"), "Should have name error");
    assert!(combined.contains("email"), "Should have email error");
    assert!(combined.contains("age"), "Should have age error");
    assert!(combined.contains("website"), "Should have website error");
}

// ============================================================================
// ERROR CONTEXT TESTS
// ============================================================================

#[test]
fn test_error_type_is_correct() {
    let invalid = LengthMinTest {
        value: "ab".to_string(),
    };
    let result = invalid.validate();
    assert!(result.is_err());

    let errors = result.unwrap_err();
    let error = &errors.errors[0];
    // Check error type is string_too_short
    assert_eq!(
        error.error_type, "string_too_short",
        "Error type should be string_too_short"
    );
}

#[test]
fn test_range_error_has_context() {
    let invalid = RangeGeTest { value: -5 };
    let result = invalid.validate();
    assert!(result.is_err());

    let errors = result.unwrap_err();
    let error = &errors.errors[0];

    // Error should have context with constraint value
    assert!(
        error.ctx.is_some() && !error.ctx.as_ref().unwrap().is_empty(),
        "Range error should have context with constraint"
    );
}

// ============================================================================
// FASTAPI-COMPATIBLE JSON OUTPUT
// ============================================================================

#[test]
fn test_validation_errors_json_format() {
    let invalid = LengthMinTest {
        value: "ab".to_string(),
    };
    let result = invalid.validate();
    assert!(result.is_err());

    let errors = result.unwrap_err();
    let json = errors.to_json();

    // Parse as JSON to verify format
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("Should be valid JSON");

    // Should have "detail" key with array of errors
    assert!(parsed.get("detail").is_some(), "Should have 'detail' key");
    let detail = parsed.get("detail").unwrap();
    assert!(detail.is_array(), "detail should be an array");

    // Each error should have required fields
    let errors_array = detail.as_array().unwrap();
    assert!(!errors_array.is_empty(), "Should have at least one error");

    let first_error = &errors_array[0];
    assert!(
        first_error.get("type").is_some(),
        "Should have 'type' field"
    );
    assert!(first_error.get("loc").is_some(), "Should have 'loc' field");
    assert!(first_error.get("msg").is_some(), "Should have 'msg' field");
}

#[test]
fn test_multiple_errors_json_format() {
    let invalid = MultipleValidators {
        username: "hi".to_string(), // too short
        age: 10,                    // too young
    };
    let result = invalid.validate();
    assert!(result.is_err());

    let errors = result.unwrap_err();
    let json = errors.to_json();

    let parsed: serde_json::Value = serde_json::from_str(&json).expect("Should be valid JSON");
    let detail = parsed.get("detail").unwrap().as_array().unwrap();

    assert_eq!(detail.len(), 2, "Should have 2 errors in JSON");
}

// ============================================================================
// OPTIONAL FIELD VALIDATION
// ============================================================================

/// Custom validator for optional email
fn validate_optional_email(value: &Option<String>) -> Result<(), String> {
    match value {
        Some(email) => {
            // Simple email check
            if email.contains('@') && email.contains('.') {
                Ok(())
            } else {
                Err("Invalid email format".to_string())
            }
        }
        None => Ok(()), // None is valid
    }
}

#[derive(Validate)]
struct OptionalFieldTest {
    #[validate(custom = validate_optional_email)]
    email: Option<String>,
}

#[test]
fn test_optional_field_none_valid() {
    let valid = OptionalFieldTest { email: None };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_optional_field_some_valid() {
    let valid = OptionalFieldTest {
        email: Some("user@example.com".to_string()),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_optional_field_some_invalid() {
    let invalid = OptionalFieldTest {
        email: Some("not-an-email".to_string()),
    };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// COMPLEX REAL-WORLD STRUCT
// ============================================================================

fn validate_username(value: &str) -> Result<(), String> {
    // Username must start with a letter
    if value.chars().next().is_some_and(char::is_alphabetic) {
        Ok(())
    } else {
        Err("Username must start with a letter".to_string())
    }
}

#[derive(Validate)]
struct CreateUserRequest {
    #[validate(length(min = 3, max = 50))]
    #[validate(custom = validate_username)]
    username: String,

    #[validate(email)]
    email: String,

    #[validate(length(min = 8, max = 128))]
    password: String,

    #[validate(range(ge = 13, le = 120))]
    age: i32,

    #[validate(url)]
    website: String,
}

#[test]
fn test_real_world_valid_user() {
    let valid = CreateUserRequest {
        username: "johndoe".to_string(),
        email: "john@example.com".to_string(),
        password: "securepassword123".to_string(),
        age: 25,
        website: "https://johndoe.com".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_real_world_invalid_username_start() {
    let invalid = CreateUserRequest {
        username: "123john".to_string(), // starts with number
        email: "john@example.com".to_string(),
        password: "securepassword123".to_string(),
        age: 25,
        website: "https://johndoe.com".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_real_world_multiple_issues() {
    let invalid = CreateUserRequest {
        username: "ab".to_string(),       // too short
        email: "invalid".to_string(),     // not an email
        password: "short".to_string(),    // too short
        age: 10,                          // too young
        website: "not-a-url".to_string(), // not a url
    };

    let result = invalid.validate();
    assert!(result.is_err());

    let errors = result.unwrap_err();
    // Should have errors for all invalid fields
    assert!(
        errors.len() >= 5,
        "Should have at least 5 validation errors"
    );
}

// ============================================================================
// VEC WITH NESTED VALIDATION THROUGH CUSTOM VALIDATOR
// ============================================================================

fn validate_tags(tags: &[String]) -> Result<(), String> {
    for (i, tag) in tags.iter().enumerate() {
        if tag.is_empty() {
            return Err(format!("Tag at index {i} cannot be empty"));
        }
        if tag.len() > 20 {
            return Err(format!("Tag at index {i} is too long (max 20 chars)"));
        }
    }
    Ok(())
}

#[derive(Validate)]
struct TaggedItem {
    #[validate(length(min = 1))]
    name: String,

    #[validate(length(min = 1, max = 10))]
    #[validate(custom = validate_tags)]
    tags: Vec<String>,
}

#[test]
fn test_vec_items_custom_validation_valid() {
    let valid = TaggedItem {
        name: "My Item".to_string(),
        tags: vec!["rust".to_string(), "web".to_string()],
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_vec_items_custom_validation_empty_tag() {
    let invalid = TaggedItem {
        name: "My Item".to_string(),
        tags: vec!["rust".to_string(), String::new()], // empty tag
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_vec_items_custom_validation_tag_too_long() {
    let invalid = TaggedItem {
        name: "My Item".to_string(),
        tags: vec!["this-tag-is-way-too-long".to_string()],
    };
    assert!(invalid.validate().is_err());
}

// ============================================================================
// UNICODE AND SPECIAL CHARACTERS
// ============================================================================

#[derive(Validate)]
struct UnicodeTest {
    #[validate(length(min = 2, max = 10))]
    text: String,
}

#[test]
fn test_unicode_length_by_chars() {
    // Unicode chars count as their character count, not byte count
    let valid = UnicodeTest {
        text: "日本".to_string(), // 2 characters (6 bytes)
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn unicode_length_enforces_both_limits_in_scalar_values() {
    for (count, valid) in [(1, false), (2, true), (3, true), (10, true), (11, false)] {
        let value = UnicodeTest {
            text: "🚀".repeat(count),
        };
        assert_eq!(value.validate().is_ok(), valid, "{count} scalar values");
    }
}

// ============================================================================
// ZERO AND NEGATIVE VALUES
// ============================================================================

#[derive(Validate)]
#[allow(clippy::modulo_one)]
struct ZeroMultipleTest {
    #[validate(multiple_of = 1)]
    value: i32,
}

#[test]
fn test_multiple_of_one_always_passes() {
    // Everything is a multiple of 1
    let valid = ZeroMultipleTest { value: 0 };
    assert!(valid.validate().is_ok());

    let also_valid = ZeroMultipleTest { value: -999 };
    assert!(also_valid.validate().is_ok());

    let still_valid = ZeroMultipleTest { value: 12345 };
    assert!(still_valid.validate().is_ok());
}

// ============================================================================
// COMBINED REGEX AND LENGTH
// ============================================================================

#[derive(Validate)]
struct SlugTest {
    #[validate(length(min = 3, max = 50))]
    #[validate(regex = "^[a-z0-9-]+$")]
    slug: String,
}

#[test]
fn test_slug_valid() {
    let valid = SlugTest {
        slug: "my-article-slug".to_string(),
    };
    assert!(valid.validate().is_ok());
}

#[test]
fn test_slug_too_short() {
    let invalid = SlugTest {
        slug: "ab".to_string(),
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_slug_invalid_chars() {
    let invalid = SlugTest {
        slug: "My Article".to_string(), // uppercase and space
    };
    assert!(invalid.validate().is_err());
}

#[test]
fn test_slug_both_length_and_pattern_fail() {
    let invalid = SlugTest {
        slug: "AB".to_string(), // too short AND uppercase
    };
    let result = invalid.validate();
    assert!(result.is_err());

    // Should have 2 errors: length and pattern
    let errors = result.unwrap_err();
    assert_eq!(errors.len(), 2, "Should have 2 errors");
}

// ============================================================================
// Phone validation tests
// ============================================================================

#[derive(fastapi_macros::Validate)]
struct PhoneTest {
    #[validate(phone)]
    phone: String,
}

#[test]
fn test_phone_valid_us() {
    let v = PhoneTest {
        phone: "+1 (555) 123-4567".to_string(),
    };
    assert!(v.validate().is_ok());
}

#[test]
fn test_phone_valid_international() {
    let v = PhoneTest {
        phone: "+44 20 7946 0958".to_string(),
    };
    assert!(v.validate().is_ok());
}

#[test]
fn test_phone_valid_digits_only() {
    let v = PhoneTest {
        phone: "5551234567".to_string(),
    };
    assert!(v.validate().is_ok());
}

#[test]
fn test_phone_invalid_too_short() {
    let v = PhoneTest {
        phone: "12345".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_invalid_letters() {
    let v = PhoneTest {
        phone: "555-CALL-ME".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_invalid_empty() {
    let v = PhoneTest {
        phone: String::new(),
    };
    assert!(v.validate().is_err());
}

// Additional phone validation edge cases (bd-apwl)
#[test]
fn test_phone_invalid_plus_in_middle() {
    // '+' should only be at the start
    let v = PhoneTest {
        phone: "555+1234567".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_invalid_consecutive_separators() {
    // No consecutive hyphens or dots
    let v = PhoneTest {
        phone: "555--1234567".to_string(),
    };
    assert!(v.validate().is_err());

    let v = PhoneTest {
        phone: "555..1234567".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_invalid_unbalanced_parens() {
    // Unbalanced parentheses
    let v = PhoneTest {
        phone: "(555 1234567".to_string(),
    };
    assert!(v.validate().is_err());

    let v = PhoneTest {
        phone: "555) 1234567".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_invalid_empty_parens() {
    // Empty parentheses
    let v = PhoneTest {
        phone: "() 5551234567".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_invalid_leading_separator() {
    // Can't start with separator (unless +)
    let v = PhoneTest {
        phone: "-5551234567".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_invalid_trailing_separator() {
    // Can't end with separator
    let v = PhoneTest {
        phone: "5551234567-".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_phone_valid_with_dots() {
    // Dots as separators are valid
    let v = PhoneTest {
        phone: "555.123.4567".to_string(),
    };
    assert!(v.validate().is_ok());
}

#[test]
fn test_phone_valid_with_multiple_spaces() {
    // Multiple spaces are allowed
    let v = PhoneTest {
        phone: "+1  555  1234567".to_string(),
    };
    assert!(v.validate().is_ok());
}

// ============================================================================
// Contains / starts_with / ends_with validation tests
// ============================================================================

#[derive(fastapi_macros::Validate)]
struct ContainsTest {
    #[validate(contains = "@")]
    value: String,
}

#[derive(fastapi_macros::Validate)]
struct StartsWithTest {
    #[validate(starts_with = "https://")]
    url: String,
}

#[derive(fastapi_macros::Validate)]
struct EndsWithTest {
    #[validate(ends_with = ".com")]
    domain: String,
}

#[test]
fn test_contains_valid() {
    let v = ContainsTest {
        value: "user@example.com".to_string(),
    };
    assert!(v.validate().is_ok());
}

#[test]
fn test_contains_invalid() {
    let v = ContainsTest {
        value: "no-at-sign".to_string(),
    };
    let err = v.validate().unwrap_err();
    assert_eq!(err.len(), 1);
}

#[test]
fn test_starts_with_valid() {
    let v = StartsWithTest {
        url: "https://example.com".to_string(),
    };
    assert!(v.validate().is_ok());
}

#[test]
fn test_starts_with_invalid() {
    let v = StartsWithTest {
        url: "http://example.com".to_string(),
    };
    assert!(v.validate().is_err());
}

#[test]
fn test_ends_with_valid() {
    let v = EndsWithTest {
        domain: "example.com".to_string(),
    };
    assert!(v.validate().is_ok());
}

#[test]
fn test_ends_with_invalid() {
    let v = EndsWithTest {
        domain: "example.org".to_string(),
    };
    assert!(v.validate().is_err());
}

// ============================================================================
// Tuple / Unit Struct Support
// ============================================================================

#[derive(Validate)]
struct TupleStructTest(
    #[validate(length(min = 3))] String,
    #[validate(range(ge = 0))] i32,
);

#[derive(Validate)]
struct UnitStructTest;

#[test]
fn test_tuple_struct_validation_uses_index_loc() {
    let v = TupleStructTest("ab".to_string(), -1);
    let err = v.validate().unwrap_err();
    assert_eq!(err.len(), 2);

    let expected0 = vec![LocItem::field("body"), LocItem::index(0)];
    let expected1 = vec![LocItem::field("body"), LocItem::index(1)];

    let locs: Vec<_> = err.errors.iter().map(|e| e.loc.clone()).collect();
    assert!(locs.iter().any(|l| l == &expected0));
    assert!(locs.iter().any(|l| l == &expected1));
}

#[test]
fn positional_struct_errors_follow_serde_input_through_wrappers_and_defaults() {
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, Validate)]
    struct Contact {
        #[serde(rename = "displayName")]
        #[validate(length(min = 2))]
        name: String,
    }

    #[derive(Deserialize, Validate)]
    struct ContactValue(#[validate(nested)] Contact);

    #[derive(Deserialize, Validate)]
    #[serde(transparent)]
    struct Visible {
        #[serde(skip)]
        cache: usize,
        #[validate(nested)]
        value: ContactValue,
    }

    fn require_positive(value: &i32) -> Result<(), &'static str> {
        if *value > 0 {
            Ok(())
        } else {
            Err("expected a positive identifier")
        }
    }

    #[derive(Deserialize, Validate)]
    struct Row(
        #[serde(skip_deserializing)] String,
        #[serde(skip_serializing)] String,
        #[validate(custom = require_positive)] i32,
        #[serde(skip)] bool,
        #[validate(nested)] Visible,
        #[serde(default)]
        #[validate(range(ge = 1))]
        u32,
    );

    let row: Row = serde_json::from_value(json!(["kept", -2, {"displayName":"x"}])).unwrap();
    let errors = row.validate().unwrap_err();
    let locations: Vec<_> = errors.errors.iter().map(|error| &error.loc).collect();
    assert_eq!(
        json!(locations),
        json!([["body", 1], ["body", 2, "displayName"], ["body", 3]])
    );
    assert_eq!(errors.errors[0].msg, "expected a positive identifier");
    let row: Row = serde_json::from_value(json!(["kept", 9, {"displayName":"ok"}, 7])).unwrap();
    assert!(row.validate().is_ok());
}

#[test]
fn skipped_tuple_fields_keep_value_validation_without_borrowing_an_input_index() {
    use serde::Deserialize;
    use serde_json::json;

    fn reject_internal(value: &i32) -> Result<(), &'static str> {
        if *value == 0 {
            Err("missing internal value")
        } else {
            Ok(())
        }
    }

    #[derive(Deserialize, Validate)]
    struct Row(
        #[serde(skip_deserializing)]
        #[validate(custom = reject_internal)]
        i32,
        #[validate(length(min = 2))] String,
    );

    let row: Row = serde_json::from_value(json!(["x"])).unwrap();
    let errors = row.validate().unwrap_err();
    assert_eq!(errors.errors.len(), 2);
    assert_eq!(errors.errors[0].msg, "missing internal value");
    assert_eq!(json!(errors.errors[0].loc), json!(["body"]));
    assert_eq!(json!(errors.errors[1].loc), json!(["body", 0]));
}

#[test]
fn test_unit_struct_validation_always_ok() {
    let v = UnitStructTest;
    assert!(v.validate().is_ok());
}

mod enum_validation {
    use super::*;
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};

    fn locations(value: &impl fastapi_core::validation::Validate) -> Value {
        let errors = value.validate().expect_err("expected invalid enum fields");
        json!(
            errors
                .errors
                .iter()
                .map(|error| &error.loc)
                .collect::<Vec<_>>()
        )
    }

    #[derive(Debug, Serialize, Deserialize, Validate)]
    struct Contact {
        #[validate(length(min = 3))]
        name: String,
        #[validate(email)]
        email: String,
    }

    #[derive(Debug, Serialize, Deserialize, Validate)]
    #[serde(
        rename_all(deserialize = "snake_case", serialize = "SCREAMING_SNAKE_CASE"),
        rename_all_fields(deserialize = "camelCase", serialize = "SCREAMING_SNAKE_CASE")
    )]
    enum External {
        Named {
            #[validate(length(min = 3))]
            display_name: String,
            #[serde(rename(deserialize = "mail", serialize = "MAIL_OUT"), alias = "email")]
            #[validate(email)]
            address: String,
        },
        #[serde(
            rename(deserialize = "payload", serialize = "PAYLOAD_OUT"),
            alias = "legacy"
        )]
        Newtype(#[validate(nested)] Contact),
        Pair(
            #[validate(length(min = 3))] String,
            #[validate(range(ge = 1))] i32,
        ),
        Maybe(#[validate(email)] Option<String>),
        #[serde(rename_all = "kebab-case")]
        Override {
            #[validate(length(min = 3))]
            display_name: String,
        },
        Unit,
    }

    #[test]
    fn external_named_fields_use_canonical_directional_input_names() {
        let value: External = serde_json::from_value(json!({
            "named": {"displayName": "x", "email": "bad"}
        }))
        .unwrap();
        assert_eq!(
            locations(&value),
            json!([["body", "named", "displayName"], ["body", "named", "mail"]])
        );
        assert_eq!(
            serde_json::to_value(&value).unwrap(),
            json!({"NAMED": {"DISPLAY_NAME": "x", "MAIL_OUT": "bad"}})
        );
        let renamed: External =
            serde_json::from_value(json!({"override": {"display-name": "x"}})).unwrap();
        assert_eq!(
            locations(&renamed),
            json!([["body", "override", "display-name"]])
        );
    }

    #[test]
    fn external_payloads_distinguish_newtypes_tuples_and_optional_values() {
        let newtype: External = serde_json::from_value(json!({
            "legacy": {"name": "x", "email": "bad"}
        }))
        .unwrap();
        assert_eq!(
            locations(&newtype),
            json!([["body", "payload", "name"], ["body", "payload", "email"]])
        );
        let pair: External = serde_json::from_value(json!({"pair": ["x", 0]})).unwrap();
        assert_eq!(
            locations(&pair),
            json!([["body", "pair", 0], ["body", "pair", 1]])
        );
        let optional: External = serde_json::from_value(json!({"maybe": "bad"})).unwrap();
        assert_eq!(locations(&optional), json!([["body", "maybe"]]));
        for payload in [json!({"maybe": null}), json!("unit")] {
            assert!(
                serde_json::from_value::<External>(payload)
                    .unwrap()
                    .validate()
                    .is_ok()
            );
        }
    }

    #[derive(Debug, Serialize, Deserialize, Validate)]
    #[serde(
        tag = "kind",
        rename_all = "snake_case",
        rename_all_fields = "camelCase"
    )]
    enum Internal {
        Named {
            #[validate(range(ge = 1))]
            retry_count: u32,
            #[validate(nested)]
            contacts: Vec<Contact>,
        },
        Newtype(#[validate(nested)] Contact),
        #[serde(other)]
        Other,
    }

    #[test]
    fn internal_variants_validate_payload_fields_without_a_variant_segment() {
        let value: Internal = serde_json::from_value(json!({
            "kind": "named", "retryCount": 0,
            "contacts": [{"name": "Ada", "email": "ada@example.com"}, {"name": "x", "email": "bad"}]
        }))
        .unwrap();
        assert_eq!(
            locations(&value),
            json!([
                ["body", "retryCount"],
                ["body", "contacts", 1, "name"],
                ["body", "contacts", 1, "email"]
            ])
        );
        let newtype: Internal = serde_json::from_value(json!({
            "kind": "newtype", "name": "x", "email": "bad"
        }))
        .unwrap();
        assert_eq!(
            locations(&newtype),
            json!([["body", "name"], ["body", "email"]])
        );
        assert!(
            serde_json::from_value::<Internal>(json!({"kind": "future"}))
                .unwrap()
                .validate()
                .is_ok()
        );
    }

    #[derive(Debug, Serialize, Deserialize, Validate)]
    #[serde(tag = "kind", content = "data", rename_all = "snake_case")]
    enum Adjacent<T> {
        Batch(#[validate(nested)] Vec<T>),
        Named {
            #[validate(email)]
            email: Option<String>,
        },
        Pair(
            #[validate(length(min = 2))] String,
            #[validate(range(gt = 0))] i32,
        ),
        Unit,
    }

    #[test]
    fn adjacent_variants_prefix_the_content_key_for_each_payload_shape() {
        let batch: Adjacent<Contact> = serde_json::from_value(json!({
            "kind": "batch", "data": [{"name": "Ada", "email": "ada@example.com"}, {"name": "Ada", "email": "bad"}]
        }))
        .unwrap();
        assert_eq!(locations(&batch), json!([["body", "data", 1, "email"]]));
        let named: Adjacent<Contact> = serde_json::from_value(json!({
            "kind": "named", "data": {"email": "bad"}
        }))
        .unwrap();
        assert_eq!(locations(&named), json!([["body", "data", "email"]]));
        let pair: Adjacent<Contact> = serde_json::from_value(json!({
            "kind": "pair", "data": ["x", 0]
        }))
        .unwrap();
        assert_eq!(
            locations(&pair),
            json!([["body", "data", 0], ["body", "data", 1]])
        );
        assert!(
            serde_json::from_value::<Adjacent<Contact>>(json!({"kind": "unit"}))
                .unwrap()
                .validate()
                .is_ok()
        );
    }

    #[derive(Debug, Deserialize, Validate)]
    #[serde(untagged)]
    enum Untagged {
        Named {
            #[validate(email)]
            email: String,
        },
        Text(#[validate(length(min = 3))] String),
        Pair(
            #[validate(length(min = 3))] String,
            #[validate(range(ge = 1))] i32,
        ),
        Unit,
    }

    #[derive(Debug, Deserialize, Validate)]
    enum Mixed {
        Known {
            #[validate(range(ge = 1))]
            count: u32,
        },
        #[serde(untagged)]
        Fallback(#[validate(nested)] Contact),
    }

    #[test]
    fn untagged_values_and_trailing_fallbacks_keep_their_actual_payload_paths() {
        for (payload, expected) in [
            (json!({"email": "bad"}), json!([["body", "email"]])),
            (json!("x"), json!([["body"]])),
            (json!(["x", 0]), json!([["body", 0], ["body", 1]])),
        ] {
            let value: Untagged = serde_json::from_value(payload).unwrap();
            assert_eq!(locations(&value), expected);
        }
        assert!(
            serde_json::from_value::<Untagged>(Value::Null)
                .unwrap()
                .validate()
                .is_ok()
        );
        let known: Mixed = serde_json::from_value(json!({"Known": {"count": 0}})).unwrap();
        assert_eq!(locations(&known), json!([["body", "Known", "count"]]));
        let fallback: Mixed = serde_json::from_value(json!({"name": "x", "email": "bad"})).unwrap();
        assert_eq!(
            locations(&fallback),
            json!([["body", "name"], ["body", "email"]])
        );
    }

    #[derive(Debug, Deserialize, Validate)]
    enum Tree<T> {
        Leaf(#[validate(nested)] T),
        Children(#[validate(nested)] Vec<Tree<T>>),
        Boxed(#[validate(nested)] Box<Self>),
        Empty,
    }

    #[test]
    fn recursive_generic_enums_validate_each_nested_active_variant() {
        let tree: Tree<Contact> = serde_json::from_value(json!({
            "Children": [
                {"Leaf": {"name": "Ada", "email": "ada@example.com"}},
                {"Boxed": {"Leaf": {"name": "x", "email": "bad"}}},
                "Empty"
            ]
        }))
        .unwrap();
        assert_eq!(
            locations(&tree),
            json!([
                ["body", "Children", 1, "Boxed", "Leaf", "name"],
                ["body", "Children", 1, "Boxed", "Leaf", "email"]
            ])
        );
        assert!(Tree::<Contact>::Empty.validate().is_ok());
    }

    #[derive(Validate)]
    enum GenericValue<Number, Text, Child, const SIZE: usize> {
        Number(#[validate(range(gt = 0, le = 10), multiple_of = 2)] Number),
        Text(#[validate(length(min = 2, max = 3))] Text),
        Children(#[validate(nested)] [Child; SIZE]),
    }

    #[derive(Validate)]
    enum WithUnchecked<T> {
        Value {
            #[validate(range(ge = 1))]
            count: u64,
            marker: T,
        },
    }

    #[test]
    fn generic_constraints_use_concrete_types_without_bounding_unchecked_fields() {
        type Model = GenericValue<u128, String, Contact, 1>;
        assert!(Model::Number(2).validate().is_ok());
        let number = Model::Number(u128::MAX);
        let errors = number.validate().unwrap_err();
        assert_eq!(errors.len(), 2);
        assert!(
            errors
                .errors
                .iter()
                .all(|error| error.loc == vec![LocItem::field("body"), LocItem::field("Number")])
        );
        assert_eq!(errors.errors[0].input, Some(json!(u128::MAX)));
        assert!(Model::Text("é🚀".to_string()).validate().is_ok());
        assert_eq!(
            locations(&Model::Text("é".to_string())),
            json!([["body", "Text"]])
        );
        assert_eq!(
            locations(&Model::Children([Contact {
                name: "Ada".to_string(),
                email: "bad".to_string()
            }])),
            json!([["body", "Children", 0, "email"]])
        );
        struct NoTraits;
        assert!(
            WithUnchecked::Value {
                count: 1,
                marker: NoTraits
            }
            .validate()
            .is_ok()
        );
    }

    #[derive(Debug, Deserialize, Validate)]
    enum SkippedFields {
        Pair(
            #[serde(skip_deserializing)] String,
            #[validate(length(min = 3))] String,
            #[serde(skip)] u32,
            #[validate(range(ge = 1))] i32,
        ),
        Named {
            #[serde(skip_deserializing)]
            internal: u32,
            #[validate(email)]
            email: String,
            #[serde(flatten)]
            extras: std::collections::HashMap<String, Value>,
        },
        #[serde(skip_deserializing)]
        Ignored(String),
    }

    #[test]
    fn input_skips_keep_tuple_wire_indices_and_ignore_unvalidated_internal_values() {
        let value: SkippedFields = serde_json::from_value(json!({"Pair": ["x", 0]})).unwrap();
        assert_eq!(
            locations(&value),
            json!([["body", "Pair", 0], ["body", "Pair", 1]])
        );
        let named: SkippedFields =
            serde_json::from_value(json!({"Named": {"email": "bad", "extra": true}})).unwrap();
        assert_eq!(locations(&named), json!([["body", "Named", "email"]]));
        assert!(
            SkippedFields::Ignored("internal".to_string())
                .validate()
                .is_ok()
        );
    }

    fn not_reserved(value: &str) -> Result<(), &'static str> {
        if value == "admin" {
            Err("reserved username")
        } else {
            Ok(())
        }
    }

    #[derive(Debug, Deserialize, Validate)]
    enum StringRules {
        Required {
            #[validate(email)]
            email: String,
            #[validate(url)]
            url: String,
            #[validate(phone)]
            phone: String,
            #[validate(regex = "^[A-Z]+$")]
            code: String,
            #[validate(contains = "@")]
            handle: String,
            #[validate(starts_with = "https://", ends_with = ".com")]
            website: String,
            #[validate(custom = not_reserved)]
            username: String,
        },
        Optional {
            #[validate(email)]
            email: Option<String>,
            #[validate(url)]
            url: Option<String>,
            #[validate(phone)]
            phone: Option<String>,
            #[validate(regex = "^[A-Z]+$")]
            code: Option<String>,
            #[validate(contains = "@")]
            handle: Option<String>,
            #[validate(starts_with = "https://", ends_with = ".com")]
            website: Option<String>,
        },
    }

    #[test]
    fn enum_bindings_reuse_string_custom_and_optional_validators_without_moves() {
        let invalid = json!({"email": "bad", "url": "bad", "phone": "bad", "code": "bad", "handle": "bad", "website": "bad", "username": "admin"});
        for (variant, count) in [("Required", 8), ("Optional", 7)] {
            let value: StringRules = serde_json::from_value(json!({variant: invalid})).unwrap();
            let errors = value.validate().unwrap_err();
            assert_eq!(errors.len(), count);
            assert!(
                errors
                    .errors
                    .iter()
                    .all(|error| error.loc[1] == LocItem::field(variant))
            );
            // Validation borrows the active variant and can be repeated.
            assert_eq!(value.validate().unwrap_err().len(), count);
        }
        let absent: StringRules = serde_json::from_value(json!({"Optional": {}})).unwrap();
        assert!(absent.validate().is_ok());
    }
}

mod nullable_aliases {
    use super::*;
    use fastapi_core::validation::{ValidationLength, ValidationNumberValue, ValidationText};
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::option::Option as MaybeValue;

    type Maybe<T> = MaybeValue<T>;

    #[derive(Debug, Default, Deserialize, Serialize, Validate)]
    struct Rules {
        #[validate(length(min = 2, max = 4))]
        label: Maybe<String>,
        #[validate(email)]
        email: MaybeValue<String>,
        #[validate(url)]
        url: Maybe<String>,
        #[validate(phone)]
        phone: Maybe<String>,
        #[validate(regex = "^[A-Z]+$")]
        code: Maybe<String>,
        #[validate(contains = "@")]
        handle: Maybe<String>,
        #[validate(starts_with = "https://", ends_with = ".com")]
        website: Maybe<String>,
        #[validate(range(ge = 10, lt = 20))]
        quantity: Maybe<u64>,
        #[validate(multiple_of = 3)]
        count: Maybe<u128>,
        #[validate(multiple_of = 0.1)]
        price: Maybe<f32>,
    }

    #[test]
    fn aliases_and_reexports_preserve_absence_and_run_every_present_rule() {
        assert!(Rules::default().validate().is_ok());
        let valid: Rules = serde_json::from_value(json!({
            "label": "é😀", "email": "ada@example.com", "url": "https://example.com",
            "phone": "+12025550123", "code": "AB", "handle": "@ada",
            "website": "https://example.com", "quantity": 10, "count": 6, "price": 0.3
        }))
        .unwrap();
        assert!(valid.validate().is_ok());

        let invalid: Rules = serde_json::from_value(json!({
            "label": "x", "email": "bad", "url": "bad", "phone": "bad",
            "code": "bad", "handle": "bad", "website": "bad",
            "quantity": 9, "count": 5, "price": 0.15
        }))
        .unwrap();
        let errors = invalid.validate().unwrap_err();
        let fields: Vec<_> = errors
            .errors
            .iter()
            .map(|error| error.loc[1].as_str().unwrap())
            .collect();
        assert_eq!(
            fields,
            [
                "label", "email", "url", "phone", "code", "handle", "website", "website",
                "quantity", "count", "price"
            ]
        );
        assert_eq!(errors.errors[0].input, Some(json!("x")));
        assert_eq!(errors.errors[8].input, Some(json!(9)));
        assert_eq!(invalid.validate().unwrap_err().len(), errors.len());

        let upper: Rules =
            serde_json::from_value(json!({"label": "abcde", "quantity": 20})).unwrap();
        assert_eq!(upper.validate().unwrap_err().len(), 2);
    }

    #[derive(Validate)]
    struct Length<T> {
        #[validate(length(min = 2, max = 4))]
        value: T,
    }

    #[derive(Validate)]
    struct Text<T> {
        #[validate(email, contains = "@", ends_with = ".com")]
        value: T,
    }

    #[derive(Validate)]
    struct Number<T> {
        #[validate(range(ge = 0, le = 10), multiple_of = 2)]
        value: T,
    }

    #[test]
    fn generic_fields_resolve_nested_optional_and_indirect_values() {
        assert!(
            Length {
                value: "é😀".to_string()
            }
            .validate()
            .is_ok()
        );
        assert!(
            Length {
                value: None::<String>
            }
            .validate()
            .is_ok()
        );
        assert!(
            Length {
                value: Some(None::<String>)
            }
            .validate()
            .is_ok()
        );
        assert!(
            Length {
                value: Box::new(None::<String>)
            }
            .validate()
            .is_ok()
        );
        assert!(
            Length {
                value: Some(Some("x".to_string()))
            }
            .validate()
            .is_err()
        );
        assert!(
            Length {
                value: Some(Vec::<u8>::new())
            }
            .validate()
            .is_err()
        );

        assert!(
            Text {
                value: None::<String>
            }
            .validate()
            .is_ok()
        );
        assert!(
            Text {
                value: Some(None::<String>)
            }
            .validate()
            .is_ok()
        );
        assert!(
            Text {
                value: Box::new(Some("ada@example.com".to_string()))
            }
            .validate()
            .is_ok()
        );
        assert_eq!(
            Text {
                value: Some(Some("bad".to_string()))
            }
            .validate()
            .unwrap_err()
            .len(),
            3
        );

        assert!(Number { value: 6u128 }.validate().is_ok());
        assert!(Number { value: None::<u64> }.validate().is_ok());
        assert!(
            Number {
                value: Some(None::<u64>)
            }
            .validate()
            .is_ok()
        );
        assert!(
            Number {
                value: Box::new(Some(8i64))
            }
            .validate()
            .is_ok()
        );
        assert!(
            Number {
                value: Some(Some(3u64))
            }
            .validate()
            .is_err()
        );
        assert!(
            Number {
                value: Some(f64::NAN)
            }
            .validate()
            .is_err()
        );
        assert!(
            Number {
                value: Some(f64::INFINITY)
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn optional_numeric_views_keep_wide_precision_and_expression_type_context() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn divisor() -> u64 {
            CALLS.fetch_add(1, Ordering::SeqCst);
            3
        }
        #[derive(Validate)]
        struct Exact {
            #[validate(range(ge = 9_007_199_254_740_993u64))]
            boundary: Maybe<u64>,
            #[validate(multiple_of = 18_446_744_073_709_551_617u128)]
            wide: Maybe<u128>,
            #[validate(multiple_of = divisor())]
            dynamic: Maybe<Maybe<u64>>,
        }
        let mut value = Exact {
            boundary: Some(9_007_199_254_740_993),
            wide: Some(18_446_744_073_709_551_617),
            dynamic: Some(None),
        };
        assert!(value.validate().is_ok());
        assert_eq!(CALLS.load(Ordering::SeqCst), 0);
        value.boundary = Some(9_007_199_254_740_992);
        value.wide = Some(18_446_744_073_709_551_618);
        value.dynamic = Some(Some(4));
        let errors = value.validate().unwrap_err();
        assert_eq!(errors.len(), 3);
        assert_eq!(
            errors.errors[0].input,
            Some(json!(9_007_199_254_740_992u64))
        );
        assert_eq!(
            errors.errors[1].input,
            Some(json!(18_446_744_073_709_551_618u128))
        );
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[derive(Serialize, Validate)]
    struct Child {
        #[validate(email)]
        email: Maybe<String>,
    }

    fn required(value: &Maybe<String>) -> Result<(), &'static str> {
        value.as_ref().map(|_| ()).ok_or("must be supplied")
    }

    #[derive(Validate)]
    struct Envelope {
        #[validate(nested)]
        children: Maybe<Vec<Maybe<Child>>>,
        #[validate(email, custom = required)]
        contact: Maybe<String>,
    }

    #[test]
    fn nested_delegation_and_custom_whole_field_semantics_survive_aliases() {
        let missing = Envelope {
            children: None,
            contact: None,
        };
        let errors = missing.validate().unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors.errors[0].msg, "must be supplied");
        assert_eq!(errors.errors[0].input, Some(json!(null)));

        let invalid = Envelope {
            children: Some(vec![
                None,
                Some(Child {
                    email: Some("bad".to_string()),
                }),
            ]),
            contact: Some("ada@example.com".to_string()),
        };
        let errors = invalid.validate().unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            serde_json::to_value(&errors.errors[0].loc).unwrap(),
            json!(["body", "children", 1, "email"])
        );
    }

    mod domain {
        use super::*;

        /// A required domain wrapper whose name must not imply optionality.
        #[derive(Serialize)]
        #[serde(transparent)]
        pub struct Option<T>(pub T);

        impl<T: ValidationLength> ValidationLength for Option<T> {
            fn validation_len(&self) -> usize {
                self.0.validation_len()
            }
        }

        impl<T: ValidationText> ValidationText for Option<T> {
            fn validation_text(&self) -> std::option::Option<&str> {
                self.0.validation_text()
            }
        }

        impl<T: ValidationNumberValue> ValidationNumberValue for Option<T> {
            type Number = T::Number;

            fn validation_number(&self) -> std::option::Option<Self::Number> {
                self.0.validation_number()
            }
        }
    }

    #[test]
    fn a_user_type_named_option_keeps_its_own_validation_contract() {
        #[derive(Validate)]
        struct Domain {
            #[validate(length(min = 3))]
            name: domain::Option<String>,
            #[validate(email)]
            email: domain::Option<String>,
            #[validate(range(ge = 1))]
            count: domain::Option<u64>,
        }
        let invalid = Domain {
            name: domain::Option("x".to_string()),
            email: domain::Option("bad".to_string()),
            count: domain::Option(0),
        };
        assert_eq!(invalid.validate().unwrap_err().len(), 3);
        let valid = Domain {
            name: domain::Option("Ada".to_string()),
            email: domain::Option("ada@example.com".to_string()),
            count: domain::Option(1),
        };
        assert!(valid.validate().is_ok());
    }

    #[derive(Deserialize, Serialize, Validate)]
    #[serde(tag = "kind", content = "value")]
    enum Choice<T> {
        Text(#[validate(length(min = 2))] Maybe<T>),
        Count(#[validate(range(ge = 1))] Maybe<u64>),
    }

    #[derive(Validate)]
    struct Tuple(#[validate(email)] Maybe<String>);

    #[test]
    fn enum_and_tuple_fields_use_the_same_type_resolved_receivers() {
        assert!(Choice::<String>::Text(None).validate().is_ok());
        let invalid = Choice::Text(Some("x".to_string()));
        let errors = invalid.validate().unwrap_err();
        assert_eq!(
            serde_json::to_value(&errors.errors[0].loc).unwrap(),
            json!(["body", "value"])
        );
        assert!(Choice::<String>::Count(Some(0)).validate().is_err());
        assert!(Tuple(None).validate().is_ok());
        assert!(Tuple(Some("bad".to_string())).validate().is_err());
    }
}
