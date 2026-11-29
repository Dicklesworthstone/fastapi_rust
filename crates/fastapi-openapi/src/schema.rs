//! JSON Schema types for OpenAPI 3.1.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// JSON Schema representation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Schema {
    /// Boolean schema (true = any, false = none).
    Boolean(bool),
    /// Reference to another schema.
    Ref(RefSchema),
    /// Enum schema (string values).
    Enum(EnumSchema),
    /// OneOf schema (union type).
    OneOf(OneOfSchema),
    /// AnyOf schema (a union whose branches may overlap).
    AnyOf(AnyOfSchema),
    /// AllOf schema (all constraints must hold).
    AllOf(AllOfSchema),
    /// Fixed-length array with a schema for each position.
    #[serde(serialize_with = "serialize_tuple_schema")]
    Tuple(TupleSchema),
    /// Array schema.
    #[serde(serialize_with = "serialize_array_schema")]
    Array(ArraySchema),
    /// Primitive type schema.
    #[serde(serialize_with = "serialize_primitive_schema")]
    Primitive(PrimitiveSchema),
    /// Object schema. Keep the all-optional object variant last when decoding.
    #[serde(serialize_with = "serialize_object_schema")]
    Object(ObjectSchema),
}

#[derive(Serialize)]
struct TypedSchema<'a, T> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    schema: &'a T,
}

fn serialize_primitive_schema<S: serde::Serializer>(
    schema: &PrimitiveSchema,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if schema.nullable {
        let mut non_null = schema.clone();
        non_null.nullable = false;
        Schema::any_of(vec![Schema::Primitive(non_null), <()>::schema()]).serialize(serializer)
    } else {
        schema.serialize(serializer)
    }
}

fn serialize_object_schema<S: serde::Serializer>(
    schema: &ObjectSchema,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    TypedSchema {
        kind: "object",
        schema,
    }
    .serialize(serializer)
}

fn serialize_array_schema<S: serde::Serializer>(
    schema: &ArraySchema,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    TypedSchema {
        kind: "array",
        schema,
    }
    .serialize(serializer)
}

fn serialize_tuple_schema<S: serde::Serializer>(
    schema: &TupleSchema,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    TypedSchema {
        kind: "array",
        schema,
    }
    .serialize(serializer)
}

impl Schema {
    /// Create a string schema.
    pub fn string() -> Self {
        Schema::Primitive(PrimitiveSchema::string())
    }

    /// Create an integer schema with optional format.
    pub fn integer(format: Option<&str>) -> Self {
        Schema::Primitive(PrimitiveSchema::integer(format))
    }

    /// Create a number schema with optional format.
    pub fn number(format: Option<&str>) -> Self {
        Schema::Primitive(PrimitiveSchema::number(format))
    }

    /// Create a boolean schema.
    pub fn boolean() -> Self {
        Schema::Primitive(PrimitiveSchema::boolean())
    }

    /// Create a reference schema.
    pub fn reference(name: &str) -> Self {
        Schema::Ref(RefSchema {
            reference: format!("#/components/schemas/{name}"),
        })
    }

    /// Create an array schema.
    pub fn array(items: Schema) -> Self {
        Schema::Array(ArraySchema {
            items: Box::new(items),
            min_items: None,
            max_items: None,
        })
    }

    /// Create an object schema with the given properties.
    pub fn object(properties: HashMap<String, Schema>, required: Vec<String>) -> Self {
        Schema::Object(ObjectSchema {
            title: None,
            description: None,
            properties,
            required,
            additional_properties: None,
        })
    }

    /// Inline Serde-flattened object fields into this object schema.
    ///
    /// Properties, their requiredness, and a single map's additional-properties
    /// schema are preserved. Inner field references remain references. Defaults
    /// on the outer flattened field do not change the inner required properties.
    ///
    /// # Panics
    ///
    /// Panics for non-object schemas, duplicate wire names, closed objects,
    /// adding fields to an existing catch-all schema, or multiple flattened
    /// fields when one has a catch-all map. Serde's map
    /// consumption order makes the latter representation ambiguous without
    /// additional type information; implement `JsonSchema` explicitly instead.
    /// These checks run while constructing the schema, before serving it.
    #[must_use]
    pub fn with_flattened_fields(mut self, fields: Vec<Self>) -> Self {
        let Self::Object(parent) = &mut self else {
            panic!("flattened fields require an object parent schema");
        };
        assert!(
            !matches!(
                parent.additional_properties.as_deref(),
                Some(Self::Boolean(false))
            ),
            "Serde flatten cannot be combined with deny_unknown_fields"
        );
        assert!(
            fields.is_empty() || parent.additional_properties.is_none(),
            "adding flattened fields to a parent with additional properties requires an explicit JsonSchema implementation"
        );
        let field_count = fields.len();
        for field in fields {
            let Self::Object(field) = field else {
                panic!(
                    "flattened fields must have object or map schemas; implement JsonSchema explicitly"
                );
            };
            assert!(
                !matches!(
                    field.additional_properties.as_deref(),
                    Some(Self::Boolean(false))
                ),
                "Serde flatten cannot be combined with deny_unknown_fields"
            );
            assert!(
                field_count == 1 || field.additional_properties.is_none(),
                "multiple flattened fields with a catch-all map require an explicit JsonSchema implementation"
            );
            for (name, schema) in field.properties {
                assert!(
                    !parent.properties.contains_key(&name),
                    "duplicate flattened property {name}; implement JsonSchema explicitly"
                );
                parent.properties.insert(name, schema);
            }
            for name in field.required {
                if !parent.required.contains(&name) {
                    parent.required.push(name);
                }
            }
            if field.additional_properties.is_some() {
                parent.additional_properties = field.additional_properties;
            }
        }
        self
    }

    /// Permit null. Non-primitive schemas use a union with the null schema.
    #[must_use]
    pub fn nullable(mut self) -> Self {
        if let Schema::Primitive(ref mut p) = self {
            p.nullable = true;
            self
        } else {
            Self::any_of(vec![self, <()>::schema()])
        }
    }

    /// Set title on this schema (if object).
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        if let Schema::Object(ref mut o) = self {
            o.title = Some(title.into());
        }
        self
    }

    /// Set description on this schema (if object).
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        if let Schema::Object(ref mut o) = self {
            o.description = Some(description.into());
        }
        self
    }

    /// Create a string enum schema with allowed values.
    pub fn string_enum(values: Vec<String>) -> Self {
        Schema::Enum(EnumSchema {
            schema_type: SchemaType::String,
            enum_values: values,
        })
    }

    /// Create a oneOf schema (union type).
    pub fn one_of(schemas: Vec<Schema>) -> Self {
        Schema::OneOf(OneOfSchema { one_of: schemas })
    }

    /// Create an inclusive union, permitting values accepted by any branch.
    pub fn any_of(schemas: Vec<Schema>) -> Self {
        Schema::AnyOf(AnyOfSchema { any_of: schemas })
    }

    /// Require all component schemas to match.
    pub fn all_of(schemas: Vec<Schema>) -> Self {
        Schema::AllOf(AllOfSchema {
            all_of: schemas,
            constraints: SchemaConstraints::default(),
        })
    }

    /// Add validation constraints without replacing the underlying type or reference.
    ///
    /// Nullable unions retain their shape, so parameter schemas can still remove
    /// the null branch when optionality means an absent query/header value.
    #[must_use]
    pub fn with_constraints(self, constraints: SchemaConstraints) -> Self {
        if constraints.is_empty() {
            return self;
        }
        match self {
            Self::Primitive(mut primitive) => {
                if matches!(primitive.schema_type, SchemaType::Null)
                    || primitive.constraints.merge(&constraints)
                {
                    Self::Primitive(primitive)
                } else {
                    let nullable = std::mem::take(&mut primitive.nullable);
                    let constrained = Self::AllOf(AllOfSchema {
                        all_of: vec![Self::Primitive(primitive)],
                        constraints,
                    });
                    if nullable {
                        constrained.nullable()
                    } else {
                        constrained
                    }
                }
            }
            Self::AnyOf(union) => Self::any_of(
                union
                    .any_of
                    .into_iter()
                    .map(|schema| schema.with_constraints(constraints.clone()))
                    .collect(),
            ),
            Self::OneOf(union) => Self::one_of(
                union
                    .one_of
                    .into_iter()
                    .map(|schema| schema.with_constraints(constraints.clone()))
                    .collect(),
            ),
            schema => Self::AllOf(AllOfSchema {
                all_of: vec![schema],
                constraints,
            }),
        }
    }

    /// Describe a length validator in the units used by the serialized type.
    ///
    /// Strings count Unicode scalar values, arrays count items, and maps count
    /// properties. References keep all applicable keywords; JSON Schema applies
    /// each only to values of its corresponding type.
    #[must_use]
    pub fn with_length_bounds(self, min: Option<usize>, max: Option<usize>) -> Self {
        if min.is_none() && max.is_none() {
            return self;
        }
        match self {
            Self::Array(mut array) => {
                if let Some(min) = min {
                    array.min_items = Some(array.min_items.map_or(min, |old| old.max(min)));
                }
                if let Some(max) = max {
                    array.max_items = Some(array.max_items.map_or(max, |old| old.min(max)));
                }
                Self::Array(array)
            }
            Self::Tuple(mut tuple) => {
                if let Some(min) = min {
                    tuple.min_items = tuple.min_items.max(min);
                }
                if let Some(max) = max {
                    tuple.max_items = tuple.max_items.min(max);
                }
                Self::Tuple(tuple)
            }
            Self::AnyOf(union) => Self::any_of(
                union
                    .any_of
                    .into_iter()
                    .map(|schema| schema.with_length_bounds(min, max))
                    .collect(),
            ),
            Self::OneOf(union) => Self::one_of(
                union
                    .one_of
                    .into_iter()
                    .map(|schema| schema.with_length_bounds(min, max))
                    .collect(),
            ),
            Self::Object(object) => Self::Object(object).with_constraints(SchemaConstraints {
                min_properties: min,
                max_properties: max,
                ..SchemaConstraints::default()
            }),
            schema @ (Self::Primitive(_) | Self::Enum(_)) => {
                schema.with_constraints(SchemaConstraints {
                    min_length: min,
                    max_length: max,
                    ..SchemaConstraints::default()
                })
            }
            schema => schema.with_constraints(SchemaConstraints {
                min_length: min,
                max_length: max,
                min_items: min,
                max_items: max,
                min_properties: min,
                max_properties: max,
                ..SchemaConstraints::default()
            }),
        }
    }

    /// Add a format hint while retaining the actual primitive type.
    ///
    /// A format is documentation for consumers, not a promise that a JSON Schema
    /// validator implements exactly the same algorithm as a runtime validator.
    #[must_use]
    pub fn with_format(self, format: &str) -> Self {
        match self {
            Self::Primitive(mut primitive) => {
                if !matches!(primitive.schema_type, SchemaType::Null) {
                    primitive.format = Some(format.to_string());
                }
                Self::Primitive(primitive)
            }
            Self::AnyOf(union) => Self::any_of(
                union
                    .any_of
                    .into_iter()
                    .map(|schema| schema.with_format(format))
                    .collect(),
            ),
            Self::OneOf(union) => Self::one_of(
                union
                    .one_of
                    .into_iter()
                    .map(|schema| schema.with_format(format))
                    .collect(),
            ),
            schema => schema,
        }
    }

    /// Describe an ordered tuple, rejecting missing or additional elements.
    pub fn tuple(items: Vec<Schema>) -> Self {
        // JSON Schema requires prefixItems to contain at least one schema.
        if items.is_empty() {
            return Self::Array(ArraySchema {
                items: Box::new(Self::Boolean(false)),
                min_items: Some(0),
                max_items: Some(0),
            });
        }
        let len = items.len();
        Schema::Tuple(TupleSchema {
            prefix_items: items,
            min_items: len,
            max_items: len,
        })
    }

    /// Add the literal discriminator used by an internally tagged Serde enum.
    ///
    /// Merge object schemas, including union branches, so
    /// `additionalProperties` applies to the payload fields and tag together.
    /// Nested external unit variants become an object property with a null
    /// value, matching Serde's internally tagged newtype serialization. Other
    /// schema forms retain their own constraints through `allOf`.
    #[must_use]
    pub fn with_discriminator(self, tag: &str, variant: &str) -> Self {
        let literal = Self::string_enum(vec![variant.to_string()]);
        match self {
            Schema::Object(mut object) => {
                object.properties.insert(tag.to_string(), literal);
                if !object.required.iter().any(|name| name == tag) {
                    object.required.push(tag.to_string());
                }
                Schema::Object(object)
            }
            Schema::Enum(inner) => Self::one_of(
                inner
                    .enum_values
                    .into_iter()
                    .map(|name| {
                        Schema::Object(ObjectSchema {
                            properties: HashMap::from([(name.clone(), <()>::schema())]),
                            required: vec![name],
                            additional_properties: Some(Box::new(Schema::Boolean(false))),
                            ..ObjectSchema::default()
                        })
                        .with_discriminator(tag, variant)
                    })
                    .collect(),
            ),
            Schema::OneOf(union) => Self::one_of(
                union
                    .one_of
                    .into_iter()
                    .map(|schema| schema.with_discriminator(tag, variant))
                    .collect(),
            ),
            Schema::AnyOf(union) => Self::any_of(
                union
                    .any_of
                    .into_iter()
                    .map(|schema| schema.with_discriminator(tag, variant))
                    .collect(),
            ),
            Schema::Primitive(primitive) if matches!(primitive.schema_type, SchemaType::Null) => {
                Self::object(
                    HashMap::from([(tag.to_string(), literal)]),
                    vec![tag.to_string()],
                )
            }
            schema => Self::all_of(vec![
                schema,
                Self::object(
                    HashMap::from([(tag.to_string(), literal)]),
                    vec![tag.to_string()],
                ),
            ]),
        }
    }
}

/// Schema reference.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefSchema {
    /// Reference path (e.g., "#/components/schemas/Item").
    #[serde(rename = "$ref")]
    pub reference: String,
}

/// Object schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ObjectSchema {
    /// Schema title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Schema description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Object properties.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub properties: HashMap<String, Schema>,
    /// Required property names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<String>,
    /// Additional properties schema.
    #[serde(
        rename = "additionalProperties",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub additional_properties: Option<Box<Schema>>,
}

/// Array schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArraySchema {
    /// Item schema.
    pub items: Box<Schema>,
    /// Minimum items.
    #[serde(rename = "minItems", default, skip_serializing_if = "Option::is_none")]
    pub min_items: Option<usize>,
    /// Maximum items.
    #[serde(rename = "maxItems", default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
}

/// Positional array validation using the OpenAPI 3.1 `prefixItems` keyword.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TupleSchema {
    /// Schema for each position, in wire order.
    #[serde(rename = "prefixItems")]
    pub prefix_items: Vec<Schema>,
    /// Required number of elements.
    #[serde(rename = "minItems")]
    pub min_items: usize,
    /// Maximum number of elements.
    #[serde(rename = "maxItems")]
    pub max_items: usize,
}

/// Enum schema with allowed values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumSchema {
    /// JSON Schema type (typically string for enums).
    #[serde(rename = "type")]
    pub schema_type: SchemaType,
    /// Allowed enum values.
    #[serde(rename = "enum")]
    pub enum_values: Vec<String>,
}

/// OneOf schema (union type).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneOfSchema {
    /// List of possible schemas.
    #[serde(rename = "oneOf")]
    pub one_of: Vec<Schema>,
}

/// Inclusive union, used for nullable types whose inner schema may allow null.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnyOfSchema {
    /// Alternatives; a value must match at least one.
    #[serde(rename = "anyOf")]
    pub any_of: Vec<Schema>,
}

/// Intersection of schema constraints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllOfSchema {
    /// Constraints that must all be satisfied.
    #[serde(rename = "allOf")]
    pub all_of: Vec<Schema>,
    /// Additional validation keywords applied to the complete intersection.
    #[serde(flatten)]
    pub constraints: SchemaConstraints,
}

/// JSON Schema validation keywords shared by primitives and constrained references.
///
/// Every keyword is optional. Length keywords apply only to their corresponding
/// JSON type, so they do not reject null in an optional field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchemaConstraints {
    /// Inclusive numeric lower bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<f64>,
    /// Inclusive numeric upper bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<f64>,
    /// Exclusive numeric lower bound.
    #[serde(
        rename = "exclusiveMinimum",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub exclusive_minimum: Option<f64>,
    /// Exclusive numeric upper bound.
    #[serde(
        rename = "exclusiveMaximum",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub exclusive_maximum: Option<f64>,
    /// Minimum Unicode scalar values in a string.
    #[serde(rename = "minLength", default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<usize>,
    /// Maximum Unicode scalar values in a string.
    #[serde(rename = "maxLength", default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<usize>,
    /// Minimum array items.
    #[serde(rename = "minItems", default, skip_serializing_if = "Option::is_none")]
    pub min_items: Option<usize>,
    /// Maximum array items.
    #[serde(rename = "maxItems", default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
    /// Minimum object properties.
    #[serde(
        rename = "minProperties",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub min_properties: Option<usize>,
    /// Maximum object properties.
    #[serde(
        rename = "maxProperties",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub max_properties: Option<usize>,
    /// Portable regular expression constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Original validator expression when no equivalent JSON Schema pattern is emitted.
    #[serde(
        rename = "x-validation-pattern",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub validation_pattern: Option<String>,
}

impl SchemaConstraints {
    fn is_empty(&self) -> bool {
        self.minimum.is_none()
            && self.maximum.is_none()
            && self.exclusive_minimum.is_none()
            && self.exclusive_maximum.is_none()
            && self.min_length.is_none()
            && self.max_length.is_none()
            && self.min_items.is_none()
            && self.max_items.is_none()
            && self.min_properties.is_none()
            && self.max_properties.is_none()
            && self.pattern.is_none()
            && self.validation_pattern.is_none()
    }

    /// Combine independent keywords in place. Conflicting keywords are retained
    /// by the caller as an intersection instead of silently replacing a bound.
    fn merge(&mut self, other: &Self) -> bool {
        macro_rules! merge_fields {
            ($($field:ident),+ $(,)?) => {
                if $(self.$field.is_some() && other.$field.is_some()
                    && self.$field != other.$field)||+
                {
                    return false;
                }
                $(if self.$field.is_none() {
                    self.$field.clone_from(&other.$field);
                })+
            };
        }
        merge_fields!(
            minimum,
            maximum,
            exclusive_minimum,
            exclusive_maximum,
            min_length,
            max_length,
            min_items,
            max_items,
            min_properties,
            max_properties,
            pattern,
            validation_pattern
        );
        true
    }
}

/// Primitive type schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrimitiveSchema {
    /// JSON Schema type.
    #[serde(rename = "type")]
    pub schema_type: SchemaType,
    /// Format hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Nullable flag (OpenAPI 3.1).
    #[serde(default, skip_serializing_if = "is_false")]
    pub nullable: bool,
    /// Validation bounds and patterns for this value.
    #[serde(flatten)]
    pub constraints: SchemaConstraints,
}

impl PrimitiveSchema {
    /// Create a string schema.
    pub fn string() -> Self {
        Self {
            schema_type: SchemaType::String,
            format: None,
            nullable: false,
            constraints: SchemaConstraints::default(),
        }
    }

    /// Create an integer schema with optional format.
    pub fn integer(format: Option<&str>) -> Self {
        Self {
            schema_type: SchemaType::Integer,
            format: format.map(String::from),
            nullable: false,
            constraints: SchemaConstraints::default(),
        }
    }

    /// Create a number schema with optional format.
    pub fn number(format: Option<&str>) -> Self {
        Self {
            schema_type: SchemaType::Number,
            format: format.map(String::from),
            nullable: false,
            constraints: SchemaConstraints::default(),
        }
    }

    /// Create a boolean schema.
    pub fn boolean() -> Self {
        Self {
            schema_type: SchemaType::Boolean,
            format: None,
            nullable: false,
            constraints: SchemaConstraints::default(),
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(b: &bool) -> bool {
    !*b
}

/// JSON Schema primitive types.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchemaType {
    /// String type.
    String,
    /// Number type (float).
    Number,
    /// Integer type.
    Integer,
    /// Boolean type.
    Boolean,
    /// Null type.
    Null,
}

/// Trait for types that can generate JSON Schema.
pub trait JsonSchema {
    /// Generate the JSON Schema for this type.
    fn schema() -> Schema;

    /// Get the schema name for use in `#/components/schemas/`.
    #[must_use]
    fn schema_name() -> Option<&'static str> {
        None
    }
}

// Implement for primitive types
impl JsonSchema for String {
    fn schema() -> Schema {
        Schema::string()
    }
}

impl JsonSchema for i64 {
    fn schema() -> Schema {
        Schema::integer(Some("int64"))
    }
}

impl JsonSchema for i32 {
    fn schema() -> Schema {
        Schema::integer(Some("int32"))
    }
}

impl JsonSchema for f64 {
    fn schema() -> Schema {
        Schema::number(Some("double"))
    }
}

impl JsonSchema for bool {
    fn schema() -> Schema {
        Schema::boolean()
    }
}

macro_rules! integer_schema {
    ($ty:ty, $format:expr) => {
        impl JsonSchema for $ty {
            fn schema() -> Schema {
                Schema::integer($format)
            }
        }
    };
}

integer_schema!(i8, Some("int8"));
integer_schema!(i16, Some("int16"));
integer_schema!(u8, Some("uint8"));
integer_schema!(u16, Some("uint16"));
integer_schema!(u32, Some("uint32"));
integer_schema!(u64, Some("uint64"));
integer_schema!(isize, Some("int64"));
integer_schema!(usize, Some("uint64"));
integer_schema!(i128, None);
integer_schema!(u128, None);

impl JsonSchema for f32 {
    fn schema() -> Schema {
        Schema::number(Some("float"))
    }
}

impl JsonSchema for &str {
    fn schema() -> Schema {
        Schema::string()
    }
}

impl JsonSchema for () {
    fn schema() -> Schema {
        Schema::Primitive(PrimitiveSchema {
            schema_type: SchemaType::Null,
            format: None,
            nullable: false,
            constraints: SchemaConstraints::default(),
        })
    }
}

impl JsonSchema for serde_json::Value {
    fn schema() -> Schema {
        Schema::Boolean(true)
    }
}

impl<T: JsonSchema, S: std::hash::BuildHasher> JsonSchema for HashMap<String, T, S> {
    fn schema() -> Schema {
        Schema::Object(ObjectSchema {
            additional_properties: Some(Box::new(T::schema())),
            ..ObjectSchema::default()
        })
    }
}

impl<T: JsonSchema> JsonSchema for std::collections::BTreeMap<String, T> {
    fn schema() -> Schema {
        <HashMap<String, T>>::schema()
    }
}

impl<T: JsonSchema> JsonSchema for Option<T> {
    fn schema() -> Schema {
        T::schema().nullable()
    }
}

impl<T: JsonSchema> JsonSchema for Vec<T> {
    fn schema() -> Schema {
        Schema::Array(ArraySchema {
            items: Box::new(T::schema()),
            min_items: None,
            max_items: None,
        })
    }
}

impl<T: JsonSchema, const N: usize> JsonSchema for [T; N] {
    fn schema() -> Schema {
        Schema::Array(ArraySchema {
            items: Box::new(T::schema()),
            min_items: Some(N),
            max_items: Some(N),
        })
    }
}

// Serde implements tuple serialization for arities 1 through 16.
macro_rules! tuple_schemas {
    () => {};
    ($first:ident $(, $rest:ident)*) => {
        impl<$first: JsonSchema $(, $rest: JsonSchema)*> JsonSchema for ($first, $($rest,)*) {
            fn schema() -> Schema {
                Schema::tuple(vec![$first::schema(), $($rest::schema()),*])
            }
        }
        tuple_schemas!($($rest),*);
    };
}

tuple_schemas!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattened_properties_preserve_inner_references() {
        let schema = Schema::object(
            HashMap::from([("id".to_owned(), Schema::integer(None))]),
            vec!["id".to_owned()],
        )
        .with_flattened_fields(vec![Schema::object(
            HashMap::from([("owner".to_owned(), Schema::reference("User"))]),
            vec!["owner".to_owned()],
        )]);
        let json = serde_json::to_value(schema).unwrap();
        assert_eq!(
            json["properties"]["owner"]["$ref"],
            "#/components/schemas/User"
        );
        assert_eq!(json["required"], serde_json::json!(["id", "owner"]));
    }

    #[test]
    #[should_panic(expected = "duplicate flattened property id")]
    fn conflicting_flattened_names_are_rejected() {
        let _ = Schema::object(
            HashMap::from([("id".to_owned(), Schema::integer(None))]),
            vec!["id".to_owned()],
        )
        .with_flattened_fields(vec![Schema::object(
            HashMap::from([("id".to_owned(), Schema::string())]),
            vec!["id".to_owned()],
        )]);
    }

    #[test]
    #[should_panic(expected = "object or map schemas")]
    fn non_object_flattened_schemas_are_rejected() {
        let _ = Schema::object(HashMap::new(), Vec::new())
            .with_flattened_fields(vec![Schema::string()]);
    }

    #[test]
    #[should_panic(expected = "deny_unknown_fields")]
    fn closed_flattened_objects_are_rejected() {
        let _ =
            Schema::object(HashMap::new(), Vec::new()).with_flattened_fields(vec![Schema::Object(
                ObjectSchema {
                    additional_properties: Some(Box::new(Schema::Boolean(false))),
                    ..ObjectSchema::default()
                },
            )]);
    }

    #[test]
    #[should_panic(expected = "parent with additional properties")]
    fn repeated_flattening_cannot_overwrite_a_catch_all_schema() {
        let schema = Schema::object(HashMap::new(), Vec::new())
            .with_flattened_fields(vec![HashMap::<String, String>::schema()]);
        let _ = schema.with_flattened_fields(vec![HashMap::<String, u32>::schema()]);
    }

    #[test]
    #[should_panic(expected = "multiple flattened fields with a catch-all map")]
    fn ambiguous_multiple_flattened_maps_are_rejected() {
        let _ = Schema::object(HashMap::new(), Vec::new()).with_flattened_fields(vec![
            HashMap::<String, u32>::schema(),
            Schema::object(HashMap::new(), Vec::new()),
        ]);
    }

    #[test]
    fn validation_keywords_round_trip_without_losing_nullable_types() {
        let schema =
            Schema::number(Some("double"))
                .nullable()
                .with_constraints(SchemaConstraints {
                    minimum: Some(-2.0),
                    exclusive_minimum: Some(-1.0),
                    maximum: Some(2.0),
                    exclusive_maximum: Some(1.0),
                    ..SchemaConstraints::default()
                });
        let json = serde_json::to_value(schema).unwrap();
        assert_eq!(json["anyOf"][0]["type"], "number");
        assert_eq!(json["anyOf"][0]["minimum"], -2.0);
        assert_eq!(json["anyOf"][0]["exclusiveMinimum"], -1.0);
        assert_eq!(json["anyOf"][0]["maximum"], 2.0);
        assert_eq!(json["anyOf"][0]["exclusiveMaximum"], 1.0);
        assert_eq!(json["anyOf"][1], serde_json::json!({"type":"null"}));
        let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    }

    #[test]
    fn constraints_preserve_references_and_existing_bounds() {
        let referenced =
            Schema::reference("Score")
                .nullable()
                .with_constraints(SchemaConstraints {
                    exclusive_minimum: Some(0.0),
                    ..SchemaConstraints::default()
                });
        let json = serde_json::to_value(referenced).unwrap();
        assert_eq!(
            json["anyOf"][0]["allOf"][0]["$ref"],
            "#/components/schemas/Score"
        );
        assert_eq!(json["anyOf"][0]["exclusiveMinimum"], 0.0);
        assert_eq!(json["anyOf"][1], serde_json::json!({"type":"null"}));
        let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);

        let bounded = Schema::integer(None)
            .with_constraints(SchemaConstraints {
                minimum: Some(1.0),
                ..SchemaConstraints::default()
            })
            .with_constraints(SchemaConstraints {
                minimum: Some(2.0),
                ..SchemaConstraints::default()
            });
        let json = serde_json::to_value(bounded).unwrap();
        assert_eq!(json["allOf"][0]["minimum"], 1.0);
        assert_eq!(json["minimum"], 2.0);
    }

    #[test]
    fn length_bounds_preserve_collection_and_format_semantics() {
        let array = <[String; 3]>::schema().with_length_bounds(Some(2), Some(4));
        let json = serde_json::to_value(array).unwrap();
        assert_eq!(json["minItems"], 3);
        assert_eq!(json["maxItems"], 3);
        assert!(json.get("minLength").is_none());

        let object = <HashMap<String, bool>>::schema().with_length_bounds(Some(1), Some(5));
        let json = serde_json::to_value(object).unwrap();
        assert_eq!(json["allOf"][0]["type"], "object");
        assert_eq!(json["minProperties"], 1);
        assert_eq!(json["maxProperties"], 5);
        let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);

        let formatted = <Option<u64>>::schema().with_format("custom-integer");
        let json = serde_json::to_value(formatted).unwrap();
        assert_eq!(json["anyOf"][0]["type"], "integer");
        assert_eq!(json["anyOf"][0]["format"], "custom-integer");
        assert_eq!(json["anyOf"][1], serde_json::json!({"type":"null"}));
    }

    #[test]
    fn native_arrays_and_tuples_describe_their_serialized_positions() {
        type Sample = ([i32; 2], bool, String);
        let value: Sample = ([3, 5], true, "ok".into());
        let actual = serde_json::to_value(value).unwrap();
        assert_eq!(actual, serde_json::json!([[3, 5], true, "ok"]));
        let schema = serde_json::to_value(Sample::schema()).unwrap();
        assert_eq!(schema["minItems"], 3);
        assert_eq!(schema["maxItems"], 3);
        let samples = &schema["prefixItems"][0];
        assert_eq!(samples["minItems"], 2);
        assert_eq!(samples["maxItems"], 2);
        assert_eq!(samples["items"]["type"], "integer");
        assert_eq!(schema["prefixItems"][1]["type"], "boolean");
        assert_eq!(schema["prefixItems"][2]["type"], "string");
        let singleton = serde_json::to_value(<(String,)>::schema()).unwrap();
        assert_eq!(singleton["prefixItems"][0]["type"], "string");
        assert_eq!(singleton["maxItems"], 1);
        let empty = serde_json::to_value(<[String; 0]>::schema()).unwrap();
        assert_eq!(empty["maxItems"], 0);
    }

    #[test]
    fn bounded_array_uses_json_schema_keywords_and_round_trips() {
        let schema = Schema::Array(ArraySchema {
            items: Box::new(Schema::integer(None)),
            min_items: Some(2),
            max_items: Some(4),
        });
        let json = serde_json::to_value(schema).unwrap();
        assert_eq!(json["type"], "array");
        assert_eq!(json["minItems"], 2);
        assert_eq!(json["maxItems"], 4);
        assert!(json["min_items"].is_null());
        assert!(json["max_items"].is_null());
        let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
        assert!(
            matches!(&decoded, Schema::Array(array) if array.min_items == Some(2) && array.max_items == Some(4))
        );
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    }

    #[test]
    fn optional_array_schema_accepts_real_null_and_retains_item_type() {
        let json = serde_json::to_value(<Option<Vec<String>>>::schema()).unwrap();
        assert_eq!(json["anyOf"][0]["type"], "array");
        assert_eq!(json["anyOf"][0]["items"]["type"], "string");
        assert_eq!(json["anyOf"][1]["type"], "null");
        let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
        assert!(matches!(&decoded, Schema::AnyOf(_)));
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    }

    #[test]
    fn nullable_unions_allow_overlapping_null_branches() {
        let any_json = serde_json::to_value(<Option<serde_json::Value>>::schema()).unwrap();
        assert_eq!(any_json["anyOf"][0], true);
        assert_eq!(any_json["anyOf"][1]["type"], "null");
        assert!(any_json["oneOf"].is_null());
        let nested = serde_json::to_value(<Option<Option<Vec<String>>>>::schema()).unwrap();
        assert_eq!(nested["anyOf"][0]["anyOf"][1]["type"], "null");
        assert_eq!(nested["anyOf"][1]["type"], "null");
        let null = serde_json::to_value(<Option<()>>::schema()).unwrap();
        assert_eq!(null["anyOf"][0]["type"], "null");
        assert_eq!(null["anyOf"][1]["type"], "null");
    }
}
