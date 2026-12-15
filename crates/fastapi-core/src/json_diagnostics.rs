//! JSON deserialization with locations from the actual Serde traversal.
//!
//! This module depends only on Serde and serde_json. It does not deserialize
//! through `Value`: raw values, borrowed strings, wide integers, custom visitors,
//! and the JSON parser's recursion limit retain their behavior. Each returned
//! error carries its own metadata, so recovered errors cannot leave stale paths.

use serde::Deserialize;
use serde::de::{
    self, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use std::borrow::Cow;
use std::fmt;

/// A location in the JSON representation, before a request/response prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Segment {
    Field(String),
    Index(usize),
}

/// The original parser error and the deepest observable location that failed.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) error: serde_json::Error,
    pub(crate) path: Vec<Segment>,
}

/// Deserialize once and reject trailing input just as `serde_json::from_slice` does.
pub(crate) fn from_slice<'de, T: Deserialize<'de>>(input: &'de [u8]) -> Result<T, Failure> {
    let mut deserializer = serde_json::Deserializer::from_slice(input);
    let value = T::deserialize(TrackedDeserializer {
        inner: &mut deserializer,
        key: None,
    })
    .map_err(|mut error| {
        error.diagnostic.path.reverse();
        Failure {
            error: error.inner,
            path: error.diagnostic.path,
        }
    })?;
    deserializer.end().map_err(|error| Failure {
        error,
        path: Vec::new(),
    })?;
    Ok(value)
}

#[derive(Debug)]
enum FieldHint {
    Unknown(String),
    Duplicate,
}

#[derive(Debug, Default)]
struct Diagnostic {
    // Accumulate from the failing child outward; reverse only at the public edge.
    path: Vec<Segment>,
    field: Option<FieldHint>,
}

impl Diagnostic {
    fn resolve_map_field(&mut self, key: Option<&str>) {
        let field = match self.field.take() {
            Some(FieldHint::Unknown(field)) if key == Some(field.as_str()) => Some(field),
            Some(FieldHint::Duplicate) => key.map(str::to_owned),
            _ => None,
        };
        if let Some(field) = field {
            self.path.push(Segment::Field(field));
        }
    }

    fn in_field(&mut self, key: Option<Cow<'_, str>>) {
        self.field = None;
        if let Some(key) = key {
            self.path.push(Segment::Field(key.into_owned()));
        } else {
            // A typed non-string key may hide its wire spelling. Retaining its
            // child's path would imply a field in the wrong object.
            self.path.clear();
        }
    }
}

#[derive(Debug)]
struct TrackedError<E> {
    inner: E,
    diagnostic: Diagnostic,
}

impl<E> TrackedError<E> {
    fn restore(inner: E, diagnostic: Option<Diagnostic>) -> Self {
        Self {
            inner,
            diagnostic: diagnostic.unwrap_or_default(),
        }
    }

    fn save(self, destination: &mut Option<Diagnostic>) -> E {
        *destination = Some(self.diagnostic);
        self.inner
    }

    fn hinted(inner: E, field: FieldHint) -> Self {
        Self {
            inner,
            diagnostic: Diagnostic {
                field: Some(field),
                ..Diagnostic::default()
            },
        }
    }
}

impl<E: fmt::Display> fmt::Display for TrackedError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(formatter)
    }
}

impl<E: std::error::Error> std::error::Error for TrackedError<E> {}

impl<E: de::Error> de::Error for TrackedError<E> {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::restore(E::custom(message), None)
    }

    fn invalid_type(unexpected: de::Unexpected<'_>, expected: &dyn de::Expected) -> Self {
        Self::restore(E::invalid_type(unexpected, expected), None)
    }

    fn invalid_value(unexpected: de::Unexpected<'_>, expected: &dyn de::Expected) -> Self {
        Self::restore(E::invalid_value(unexpected, expected), None)
    }

    fn invalid_length(length: usize, expected: &dyn de::Expected) -> Self {
        Self::restore(E::invalid_length(length, expected), None)
    }

    fn unknown_variant(variant: &str, expected: &'static [&'static str]) -> Self {
        Self::restore(E::unknown_variant(variant, expected), None)
    }

    fn unknown_field(field: &str, expected: &'static [&'static str]) -> Self {
        Self::hinted(
            E::unknown_field(field, expected),
            FieldHint::Unknown(field.to_owned()),
        )
    }

    fn missing_field(field: &'static str) -> Self {
        // A missing field can be reported after Serde buffers and revisits a
        // nested value. Its name is useful in the original message, but it is
        // not evidence that the field belongs to the currently visited map.
        Self::restore(E::missing_field(field), None)
    }

    fn duplicate_field(field: &'static str) -> Self {
        Self::hinted(E::duplicate_field(field), FieldHint::Duplicate)
    }
}

struct TrackedDeserializer<'a, 'de, D> {
    inner: D,
    key: Option<&'a mut Option<Cow<'de, str>>>,
}

macro_rules! deserialize_forward {
    ($method:ident $(, $argument:ident : $type:ty)*) => {
        deserialize_forward!(@ $method, false $(, $argument: $type)*);
    };
    (@ $method:ident, $opaque_maps:expr $(, $argument:ident : $type:ty)*) => {
        fn $method<V>(self, $($argument: $type,)* visitor: V) -> Result<V::Value, Self::Error>
        where V: Visitor<'de> {
            let mut diagnostic = None;
            self.inner
                .$method($($argument,)* VisitorBridge {
                    inner: visitor,
                    diagnostic: &mut diagnostic,
                    key: self.key,
                    entered: None,
                    opaque_maps: $opaque_maps,
                })
                .map_err(|error| TrackedError::restore(error, diagnostic))
        }
    };
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for TrackedDeserializer<'_, 'de, D> {
    type Error = TrackedError<D::Error>;

    deserialize_forward!(@ deserialize_any, true);
    deserialize_forward!(deserialize_bool);
    deserialize_forward!(deserialize_i8);
    deserialize_forward!(deserialize_i16);
    deserialize_forward!(deserialize_i32);
    deserialize_forward!(deserialize_i64);
    deserialize_forward!(deserialize_i128);
    deserialize_forward!(deserialize_u8);
    deserialize_forward!(deserialize_u16);
    deserialize_forward!(deserialize_u32);
    deserialize_forward!(deserialize_u64);
    deserialize_forward!(deserialize_u128);
    deserialize_forward!(deserialize_f32);
    deserialize_forward!(deserialize_f64);
    deserialize_forward!(deserialize_char);
    deserialize_forward!(deserialize_str);
    deserialize_forward!(deserialize_string);
    deserialize_forward!(deserialize_bytes);
    deserialize_forward!(deserialize_byte_buf);
    deserialize_forward!(deserialize_option);
    deserialize_forward!(deserialize_unit);
    deserialize_forward!(deserialize_unit_struct, name: &'static str);
    deserialize_forward!(@ deserialize_newtype_struct, true, name: &'static str);
    deserialize_forward!(deserialize_seq);
    deserialize_forward!(deserialize_tuple, length: usize);
    deserialize_forward!(deserialize_tuple_struct, name: &'static str, length: usize);
    deserialize_forward!(deserialize_map);
    deserialize_forward!(deserialize_struct, name: &'static str, fields: &'static [&'static str]);
    deserialize_forward!(deserialize_enum, name: &'static str, variants: &'static [&'static str]);
    deserialize_forward!(deserialize_identifier);
    deserialize_forward!(deserialize_ignored_any);

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

struct VisitorBridge<'a, 'de, V> {
    inner: V,
    diagnostic: &'a mut Option<Diagnostic>,
    key: Option<&'a mut Option<Cow<'de, str>>>,
    entered: Option<&'a mut bool>,
    opaque_maps: bool,
}

macro_rules! visit_scalar {
    ($method:ident $(, $argument:ident : $type:ty)*) => {
        fn $method<E: de::Error>(self, $($argument: $type,)*) -> Result<Self::Value, E> {
            if let Some(entered) = self.entered { *entered = true; }
            self.inner
                .$method::<TrackedError<E>>($($argument,)*)
                .map_err(|error| error.save(self.diagnostic))
        }
    };
}

impl<'de, V: Visitor<'de>> Visitor<'de> for VisitorBridge<'_, 'de, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    visit_scalar!(visit_bool, value: bool);
    visit_scalar!(visit_i8, value: i8);
    visit_scalar!(visit_i16, value: i16);
    visit_scalar!(visit_i32, value: i32);
    visit_scalar!(visit_i64, value: i64);
    visit_scalar!(visit_i128, value: i128);
    visit_scalar!(visit_u8, value: u8);
    visit_scalar!(visit_u16, value: u16);
    visit_scalar!(visit_u32, value: u32);
    visit_scalar!(visit_u64, value: u64);
    visit_scalar!(visit_u128, value: u128);
    visit_scalar!(visit_f32, value: f32);
    visit_scalar!(visit_f64, value: f64);
    visit_scalar!(visit_char, value: char);
    visit_scalar!(visit_unit);
    visit_scalar!(visit_none);

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        if let Some(key) = self.key {
            *key = Some(Cow::Owned(value.to_owned()));
        }
        self.inner
            .visit_str::<TrackedError<E>>(value)
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        if let Some(key) = self.key {
            *key = Some(Cow::Borrowed(value));
        }
        self.inner
            .visit_borrowed_str::<TrackedError<E>>(value)
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        if let Some(key) = self.key {
            *key = Some(Cow::Owned(value.clone()));
        }
        self.inner
            .visit_string::<TrackedError<E>>(value)
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        if let Some(key) = self.key {
            *key = std::str::from_utf8(value)
                .ok()
                .map(|value| Cow::Owned(value.to_owned()));
        }
        self.inner
            .visit_bytes::<TrackedError<E>>(value)
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_borrowed_bytes<E: de::Error>(self, value: &'de [u8]) -> Result<Self::Value, E> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        if let Some(key) = self.key {
            *key = std::str::from_utf8(value).ok().map(Cow::Borrowed);
        }
        self.inner
            .visit_borrowed_bytes::<TrackedError<E>>(value)
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_byte_buf<E: de::Error>(self, value: Vec<u8>) -> Result<Self::Value, E> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        if let Some(key) = self.key {
            *key = std::str::from_utf8(&value)
                .ok()
                .map(|value| Cow::Owned(value.to_owned()));
        }
        self.inner
            .visit_byte_buf::<TrackedError<E>>(value)
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        self.inner
            .visit_some(TrackedDeserializer {
                inner: deserializer,
                key: self.key,
            })
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        self.inner
            .visit_newtype_struct(TrackedDeserializer {
                inner: deserializer,
                key: self.key,
            })
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, access: A) -> Result<Self::Value, A::Error> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        self.inner
            .visit_seq(Sequence {
                inner: access,
                index: 0,
            })
            .map_err(|error| error.save(self.diagnostic))
    }

    fn visit_map<A: MapAccess<'de>>(self, access: A) -> Result<Self::Value, A::Error> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        let mut key = None;
        self.inner
            .visit_map(Mapping {
                inner: access,
                key: &mut key,
            })
            .map_err(|mut error| {
                if self.opaque_maps {
                    // deserialize_any and newtype protocols can expose synthetic
                    // maps for a JSON number or RawValue. Their keys are not
                    // proven wire fields. Explicit typed child deserializers
                    // establish their own traversal before reaching this edge.
                    error.diagnostic.path.clear();
                    error.diagnostic.field = None;
                } else {
                    error.diagnostic.resolve_map_field(key.as_deref());
                }
                error.save(self.diagnostic)
            })
    }

    fn visit_enum<A: EnumAccess<'de>>(self, access: A) -> Result<Self::Value, A::Error> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        self.inner
            .visit_enum(Enumeration(access))
            .map_err(|error| error.save(self.diagnostic))
    }
}

struct SeedBridge<'a, 'de, S> {
    inner: S,
    diagnostic: &'a mut Option<Diagnostic>,
    key: Option<&'a mut Option<Cow<'de, str>>>,
    entered: Option<&'a mut bool>,
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for SeedBridge<'_, 'de, S> {
    type Value = S::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if let Some(entered) = self.entered {
            *entered = true;
        }
        self.inner
            .deserialize(TrackedDeserializer {
                inner: deserializer,
                key: self.key,
            })
            .map_err(|mut error| {
                // A remaining hint may come from opaque Serde Content buffering.
                // Only an observed map visitor can turn it into a wire location.
                error.diagnostic.field = None;
                error.save(self.diagnostic)
            })
    }
}

struct Sequence<A> {
    inner: A,
    index: usize,
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Sequence<A> {
    type Error = TrackedError<A::Error>;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Self::Error> {
        let mut diagnostic = None;
        let mut entered = false;
        let result = self.inner.next_element_seed(SeedBridge {
            inner: seed,
            diagnostic: &mut diagnostic,
            key: None,
            entered: Some(&mut entered),
        });
        let index = self.index;
        if entered {
            self.index += 1;
        }
        result.map_err(|error| {
            let mut error = TrackedError::restore(error, diagnostic);
            error.diagnostic.path.push(Segment::Index(index));
            error
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct Mapping<'a, 'de, A> {
    inner: A,
    key: &'a mut Option<Cow<'de, str>>,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Mapping<'_, 'de, A> {
    type Error = TrackedError<A::Error>;

    fn next_key_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Self::Error> {
        let mut diagnostic = None;
        *self.key = None;
        self.inner
            .next_key_seed(SeedBridge {
                inner: seed,
                diagnostic: &mut diagnostic,
                key: Some(self.key),
                entered: None,
            })
            .map_err(|error| {
                let mut error = TrackedError::restore(error, diagnostic);
                error.diagnostic.in_field(self.key.take());
                error
            })
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<S::Value, Self::Error> {
        let mut diagnostic = None;
        let result = self.inner.next_value_seed(SeedBridge {
            inner: seed,
            diagnostic: &mut diagnostic,
            key: None,
            entered: None,
        });
        match result {
            Ok(value) => {
                *self.key = None;
                Ok(value)
            }
            Err(error) => {
                let mut error = TrackedError::restore(error, diagnostic);
                error.diagnostic.in_field(self.key.take());
                Err(error)
            }
        }
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct Enumeration<A>(A);

impl<'de, A: EnumAccess<'de>> EnumAccess<'de> for Enumeration<A> {
    type Error = TrackedError<A::Error>;
    type Variant = Variant<'de, A::Variant>;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Self::Variant), Self::Error> {
        let mut diagnostic = None;
        let mut key = None;
        self.0
            .variant_seed(SeedBridge {
                inner: seed,
                diagnostic: &mut diagnostic,
                key: Some(&mut key),
                entered: None,
            })
            .map(|(value, inner)| (value, Variant { inner, key }))
            .map_err(|error| TrackedError::restore(error, diagnostic))
    }
}

struct Variant<'de, A> {
    inner: A,
    key: Option<Cow<'de, str>>,
}

macro_rules! variant_visitor {
    ($method:ident, $argument:ident: $type:ty) => {
        fn $method<V: Visitor<'de>>(
            self,
            $argument: $type,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            let mut diagnostic = None;
            let mut entered = false;
            self.inner
                .$method(
                    $argument,
                    VisitorBridge {
                        inner: visitor,
                        diagnostic: &mut diagnostic,
                        key: None,
                        entered: Some(&mut entered),
                        opaque_maps: false,
                    },
                )
                .map_err(|error| {
                    let mut error = TrackedError::restore(error, diagnostic);
                    if entered {
                        error.diagnostic.in_field(self.key);
                    }
                    error
                })
        }
    };
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for Variant<'de, A> {
    type Error = TrackedError<A::Error>;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.inner
            .unit_variant()
            .map_err(|error| TrackedError::restore(error, None))
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<S::Value, Self::Error> {
        let mut diagnostic = None;
        let mut entered = false;
        self.inner
            .newtype_variant_seed(SeedBridge {
                inner: seed,
                diagnostic: &mut diagnostic,
                key: None,
                entered: Some(&mut entered),
            })
            .map_err(|error| {
                let mut error = TrackedError::restore(error, diagnostic);
                // A unit variant string has no payload: do not invent a map key.
                if entered {
                    error.diagnostic.in_field(self.key);
                }
                error
            })
    }

    variant_visitor!(tuple_variant, length: usize);
    variant_visitor!(struct_variant, fields: &'static [&'static str]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use std::collections::BTreeMap;

    fn failure<T: DeserializeOwned>(input: &str) -> Failure {
        from_slice::<T>(input.as_bytes())
            .err()
            .expect("input must fail")
    }

    fn field(name: &str) -> Segment {
        Segment::Field(name.to_owned())
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Item {
        #[serde(rename = "unit-price", alias = "price")]
        _price: u64,
    }

    #[derive(Deserialize)]
    struct Batch<T> {
        #[serde(rename = "line-items", alias = "items")]
        items: Vec<T>,
    }

    #[test]
    fn nested_errors_use_wire_aliases_and_numeric_indices() {
        let input = r#"{"items":[{"unit-price":1},{"price":"bad"}]}"#;
        let error = failure::<Batch<Item>>(input);
        assert!(error.error.is_data());
        assert_eq!(
            error.path,
            [field("items"), Segment::Index(1), field("price")]
        );
        let original = serde_json::from_str::<Batch<Item>>(input).err().unwrap();
        assert_eq!(error.error.to_string(), original.to_string());
        assert_eq!(
            (error.error.line(), error.error.column()),
            (original.line(), original.column())
        );
        assert_eq!(failure::<Option<Batch<Item>>>(input).path, error.path);
    }

    #[test]
    fn missing_unknown_and_duplicate_fields_keep_the_correct_key() {
        let missing = failure::<Batch<Item>>(r#"{"items":[{}]}"#);
        assert_eq!(missing.path, [field("items"), Segment::Index(0)]);
        assert!(
            missing
                .error
                .to_string()
                .contains("missing field `unit-price`")
        );
        for (input, expected) in [
            (r#"{"items":[{"extra/key":1}]}"#, "extra/key"),
            (r#"{"items":[{"unit-price":1,"price":2}]}"#, "price"),
            (r#"{"items":[{"price":1,"unit-price":2}]}"#, "unit-price"),
        ] {
            let error = failure::<Batch<Item>>(input);
            assert!(error.error.is_data());
            assert_eq!(
                error.path,
                [field("items"), Segment::Index(0), field(expected)],
                "{input}"
            );
        }
    }

    #[test]
    fn map_keys_are_literal_fields_including_numbers_punctuation_and_escapes() {
        type Model = BTreeMap<String, Vec<BTreeMap<String, u64>>>;
        for (input, key) in [
            (r#"{"0":[{"a/b~.[x]":"bad"}]}"#, "a/b~.[x]"),
            (r#"{"0":[{"":"bad"}]}"#, ""),
            (r#"{"0":[{"\u2603\n":"bad"}]}"#, "☃\n"),
        ] {
            let error = failure::<Model>(input);
            assert_eq!(error.path, [field("0"), Segment::Index(0), field(key)]);
        }
        // A numeric key visitor does not expose the original JSON string. Stop
        // at the enclosing map instead of manufacturing a missing path segment.
        assert!(
            failure::<BTreeMap<u32, Vec<Item>>>(r#"{"7":[{"price":"bad"}]}"#)
                .path
                .is_empty()
        );
    }

    #[test]
    fn newtypes_recursive_models_and_tuple_arrays_preserve_locations() {
        #[derive(Deserialize)]
        struct Wrapped(Batch<Item>);
        #[derive(Deserialize)]
        #[serde(transparent)]
        struct Transparent(Wrapped);
        #[derive(Deserialize)]
        struct Node {
            #[serde(rename = "children", default)]
            _children: Vec<Node>,
            #[serde(rename = "value")]
            _value: u32,
        }
        let input = r#"{"items":[{"price":false}]}"#;
        let accepted: Transparent = from_slice(br#"{"items":[{"price":1}]}"#).unwrap();
        assert_eq!(((accepted.0).0).items.len(), 1);
        assert_eq!(
            failure::<Transparent>(input).path,
            [field("items"), Segment::Index(0), field("price")]
        );
        assert_eq!(
            failure::<Node>(r#"{"value":1,"children":[{"value":"bad"}]}"#).path,
            [field("children"), Segment::Index(0), field("value")]
        );
        assert_eq!(
            failure::<(u32, Vec<u32>)>(r#"[1,[2,"bad"]]"#).path,
            [Segment::Index(1), Segment::Index(1)]
        );
        assert_eq!(failure::<Item>(r#"["bad"]"#).path, [Segment::Index(0)]);
    }

    #[test]
    fn tagged_enum_payloads_use_wire_variants_without_inventing_string_fields() {
        #[derive(Deserialize)]
        enum Event {
            #[serde(rename = "record", alias = "old-record")]
            Record {
                #[serde(rename = "count")]
                _count: u32,
            },
            Tuple(u32, u32),
            Items(Vec<Item>),
            Empty,
        }
        if let Event::Tuple(first, second) = from_slice(br#"{"Tuple":[1,2]}"#).unwrap() {
            assert_eq!((first, second), (1, 2));
        } else {
            panic!("wrong accepted variant");
        }
        if let Event::Items(items) = from_slice(br#"{"Items":[]}"#).unwrap() {
            assert!(items.is_empty());
        } else {
            panic!("wrong accepted variant");
        }
        assert_eq!(
            failure::<Event>(r#"{"old-record":{"count":"bad"}}"#).path,
            [field("old-record"), field("count")]
        );
        assert_eq!(
            failure::<Event>(r#"{"Tuple":[1,"bad"]}"#).path,
            [field("Tuple"), Segment::Index(1)]
        );
        assert_eq!(
            failure::<Event>(r#"{"Items":[{"price":"bad"}]}"#).path,
            [field("Items"), Segment::Index(0), field("price")]
        );
        assert!(failure::<Event>(r#""record""#).path.is_empty());
        assert!(failure::<Event>(r#""unknown""#).path.is_empty());
    }

    #[test]
    fn buffered_untagged_and_internal_enums_stop_at_the_observable_value() {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Choice {
            Items(Batch<Item>),
            Text(String),
        }
        #[derive(Deserialize)]
        #[serde(tag = "kind")]
        enum Tagged {
            Items {
                #[serde(rename = "nested")]
                _nested: Item,
            },
        }
        #[derive(Deserialize)]
        struct Envelope<T> {
            #[serde(rename = "choice")]
            _choice: T,
            #[serde(rename = "after")]
            _after: u32,
        }
        match from_slice::<Choice>(br#""accepted""#).unwrap() {
            Choice::Text(value) => assert_eq!(value, "accepted"),
            Choice::Items(value) => assert!(value.items.is_empty()),
        }
        assert_eq!(
            failure::<Envelope<Choice>>(r#"{"choice":{"items":[{"price":"bad"}]},"after":1}"#).path,
            [field("choice")]
        );
        assert_eq!(
            failure::<Envelope<Choice>>(r#"{"choice":"accepted","after":"bad"}"#).path,
            [field("after")]
        );
        assert_eq!(
            failure::<Envelope<Tagged>>(r#"{"choice":{"kind":"Items","nested":{}},"after":1}"#)
                .path,
            [field("choice")]
        );
    }

    #[test]
    fn borrowed_strings_wide_integers_raw_values_and_numbers_are_unchanged() {
        #[derive(Deserialize)]
        struct Exact<'a> {
            name: &'a str,
            unsigned: u128,
            signed: i128,
            raw: Box<serde_json::value::RawValue>,
            number: serde_json::Number,
        }
        let input = br#"{"name":"borrowed","unsigned":340282366920938463463374607431768211455,"signed":-170141183460469231731687303715884105728,"raw":{ "untouched" : [1, 2] },"number":1234567890123456789012345678901234567890}"#;
        let tracked: Exact<'_> = from_slice(input).unwrap();
        let original: Exact<'_> = serde_json::from_slice(input).unwrap();
        assert_eq!(tracked.name, "borrowed");
        assert_eq!(tracked.name.as_ptr(), original.name.as_ptr());
        assert_eq!(tracked.unsigned, u128::MAX);
        assert_eq!(tracked.signed, i128::MIN);
        assert_eq!(tracked.raw.get(), original.raw.get());
        assert_eq!(tracked.number, original.number);
        assert_eq!(tracked.raw.get(), r#"{ "untouched" : [1, 2] }"#);
    }

    #[test]
    fn syntax_eof_trailing_input_and_recursion_limits_keep_parser_categories() {
        for input in [
            "{",
            r#"{"items":[}"#,
            r#"{"items":[]} null"#,
            r#"{"items":[]} trailing"#,
            r#"{"items":[{"price":"bad"}]}"#,
        ] {
            let tracked = failure::<Batch<Item>>(input);
            let original = serde_json::from_str::<Batch<Item>>(input).err().unwrap();
            assert_eq!(tracked.error.classify(), original.classify(), "{input}");
            assert_eq!(tracked.error.to_string(), original.to_string(), "{input}");
            assert_eq!(
                (tracked.error.line(), tracked.error.column()),
                (original.line(), original.column())
            );
        }
        let input = format!("{}0{}", "[".repeat(130), "]".repeat(130));
        let tracked = failure::<serde_json::Value>(&input);
        let original = serde_json::from_str::<serde_json::Value>(&input).unwrap_err();
        assert_eq!(tracked.error.to_string(), original.to_string());
        assert!(from_slice::<Option<Item>>(b"null").unwrap().is_none());
    }

    struct Rejected;

    impl<'de> Deserialize<'de> for Rejected {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            let _consumed = String::deserialize(deserializer)?;
            Err(de::Error::custom("recoverable application rejection"))
        }
    }

    #[derive(Debug)]
    struct Recovered;

    impl<'de> Deserialize<'de> for Recovered {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct RecoveryVisitor;
            impl<'de> Visitor<'de> for RecoveryVisitor {
                type Value = Recovered;
                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("a discarded string followed by an integer")
                }
                fn visit_seq<A: SeqAccess<'de>>(
                    self,
                    mut sequence: A,
                ) -> Result<Recovered, A::Error> {
                    let recovered: Result<Option<Rejected>, _> = sequence.next_element();
                    assert!(recovered.is_err());
                    let _value = sequence.next_element::<u32>()?;
                    Ok(Recovered)
                }
            }
            deserializer.deserialize_seq(RecoveryVisitor)
        }
    }

    #[test]
    fn recovered_sequence_errors_do_not_poison_later_indices_or_siblings() {
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "recovered")]
            _recovered: Recovered,
            #[serde(rename = "tail")]
            _tail: u32,
        }
        assert!(from_slice::<Recovered>(br#"["discard",42]"#).is_ok());
        assert_eq!(
            failure::<Recovered>(r#"["discard","bad"]"#).path,
            [Segment::Index(1)]
        );
        assert_eq!(
            failure::<Envelope>(r#"{"recovered":["discard",42],"tail":"bad"}"#).path,
            [field("tail")]
        );
    }

    #[test]
    fn recovered_map_errors_do_not_poison_a_later_key_or_custom_error() {
        struct RecoveryMap;
        impl<'de> Deserialize<'de> for RecoveryMap {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct RecoveryVisitor;
                impl<'de> Visitor<'de> for RecoveryVisitor {
                    type Value = RecoveryMap;
                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("a discarded value followed by a number")
                    }
                    fn visit_map<A: MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<RecoveryMap, A::Error> {
                        let _first = map.next_key::<String>()?;
                        assert!(map.next_value::<Rejected>().is_err());
                        let _second = map.next_key::<String>()?;
                        let _value = map.next_value::<u32>()?;
                        let _end = map.next_key::<String>()?;
                        Err(de::Error::custom("map-level application rejection"))
                    }
                }
                deserializer.deserialize_map(RecoveryVisitor)
            }
        }
        assert_eq!(
            failure::<RecoveryMap>(r#"{"discard":"first","actual":"bad"}"#).path,
            [field("actual")]
        );
        let recovered = failure::<RecoveryMap>(r#"{"discard":"first","actual":42}"#);
        assert!(recovered.path.is_empty());
        assert!(
            recovered
                .error
                .to_string()
                .contains("map-level application rejection")
        );
    }

    #[test]
    fn custom_deserialization_executes_once_and_retains_human_readable_mode() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        struct Counted;
        impl<'de> Deserialize<'de> for Counted {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                CALLS.fetch_add(1, Ordering::SeqCst);
                assert!(deserializer.is_human_readable());
                let _number = u128::deserialize(deserializer)?;
                Ok(Counted)
            }
        }
        assert!(from_slice::<Counted>(u128::MAX.to_string().as_bytes()).is_ok());
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn flattened_buffered_children_do_not_invent_missing_or_unknown_descendants() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Leaf {
            #[serde(rename = "leaf")]
            _leaf: u32,
        }
        #[derive(Deserialize)]
        struct Child {
            #[serde(rename = "nested")]
            _nested: Leaf,
        }
        #[derive(Deserialize)]
        struct Flat {
            #[serde(rename = "direct", default)]
            _direct: u32,
            #[serde(flatten)]
            _child: Child,
        }
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "payload")]
            _payload: Flat,
        }
        for input in [
            r#"{"payload":{"nested":{}}}"#,
            r#"{"payload":{"nested":{"surprise":1}}}"#,
        ] {
            assert_eq!(failure::<Envelope>(input).path, [field("payload")]);
        }
        assert_eq!(
            failure::<Envelope>(r#"{"payload":{"direct":"bad","nested":{"leaf":1}}}"#).path,
            [field("payload"), field("direct")]
        );
    }

    #[test]
    fn custom_field_hooks_after_consuming_a_value_do_not_reuse_its_key() {
        struct CustomFieldError;
        impl<'de> Deserialize<'de> for CustomFieldError {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct CustomVisitor;
                impl<'de> Visitor<'de> for CustomVisitor {
                    type Value = CustomFieldError;
                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str("an application-controlled object")
                    }
                    fn visit_map<A: MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Self::Value, A::Error> {
                        let _key = map.next_key::<String>()?;
                        let kind = map.next_value::<String>()?;
                        match kind.as_str() {
                            "unknown" => Err(de::Error::unknown_field("old", &["old"])),
                            "duplicate" => Err(de::Error::duplicate_field("old")),
                            _ => Err(de::Error::missing_field("unobserved")),
                        }
                    }
                }
                deserializer.deserialize_struct("CustomFieldError", &["old"], CustomVisitor)
            }
        }
        for kind in ["unknown", "duplicate", "missing"] {
            let input = format!(r#"{{"old":"{kind}"}}"#);
            assert!(
                failure::<CustomFieldError>(&input).path.is_empty(),
                "{kind}"
            );
        }
    }

    #[test]
    fn adjacent_tagged_buffered_fields_never_reuse_outer_field_names() {
        #[derive(Deserialize)]
        #[serde(tag = "kind", content = "data")]
        enum Adjacent {
            Record {
                #[serde(rename = "kind")]
                _kind: u32,
            },
        }
        #[derive(Deserialize)]
        struct Envelope {
            #[serde(rename = "event")]
            _event: Adjacent,
        }
        // The payload's absent `kind` must not be mistaken for the outer enum tag.
        for input in [
            r#"{"event":{"data":{},"kind":"Record"}}"#,
            r#"{"event":{"data":{"kind":"bad"},"kind":"Record"}}"#,
        ] {
            assert_eq!(failure::<Envelope>(input).path, [field("event")]);
        }
        assert_eq!(
            failure::<Envelope>(r#"{"event":{"kind":"Record","data":{}}}"#).path,
            [field("event"), field("data")]
        );
        assert_eq!(
            failure::<Envelope>(r#"{"event":{"kind":"Record","data":{"kind":"bad"}}}"#).path,
            // Serde decodes this payload through deserialize_any too, so the
            // map's physical representation cannot be proven at that boundary.
            [field("event"), field("data")]
        );
    }

    #[test]
    fn synthetic_maps_do_not_add_protocol_fields_to_json_locations() {
        struct NumericMapVisitor;
        impl<'de> Visitor<'de> for NumericMapVisitor {
            type Value = ();
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map with an integer value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                let _key = map.next_key::<String>()?;
                let _value = map.next_value::<u32>()?;
                Ok(())
            }
        }
        struct AnyMap;
        impl<'de> Deserialize<'de> for AnyMap {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer
                    .deserialize_any(NumericMapVisitor)
                    .map(|()| Self)
            }
        }
        struct RawMap;
        impl<'de> Deserialize<'de> for RawMap {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                // Exercise serde_json's RawValue protocol; production never
                // recognizes or filters these private token names.
                deserializer
                    .deserialize_newtype_struct("$serde_json::private::RawValue", NumericMapVisitor)
                    .map(|()| Self)
            }
        }
        let number = u128::MAX.to_string();
        let error = failure::<AnyMap>(&number);
        let original = serde_json::from_str::<AnyMap>(&number).err().unwrap();
        assert_eq!(error.error.to_string(), original.to_string());
        assert!(
            error.path.is_empty(),
            "synthetic Number map must stay at its JSON value"
        );
        assert!(failure::<RawMap>(r#"{"value":1}"#).path.is_empty());
        assert!(failure::<AnyMap>(r#"{"value":"bad"}"#).path.is_empty());
        assert_eq!(
            failure::<BTreeMap<String, u32>>(r#"{"value":"bad"}"#).path,
            [field("value")]
        );
    }
}
