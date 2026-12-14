//! JSON Schema types for OpenAPI 3.1.

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// JSON Schema representation.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Schema {
    /// Boolean schema (true = any, false = none).
    Boolean(bool),
    /// A self-contained schema with definitions for recursive models.
    WithDefinitions(DefinitionsSchema),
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
    /// Schema with an explicit object type.
    #[serde(serialize_with = "serialize_object_schema")]
    Object(ObjectSchema),
    /// A JSON Schema object whose keywords cannot be represented by a typed variant.
    ///
    /// This preserves constraints, annotations, extensions, and reference siblings
    /// without interpreting arbitrary instance data as schemas. Deserialization
    /// accepts schema objects and booleans; it does not validate a meta-schema.
    Raw(serde_json::Map<String, serde_json::Value>),
}

impl<'de> Deserialize<'de> for Schema {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        // Serde's untagged content buffer does not represent i128/u128. Keep
        // exact JSON numbers in a Value once at this boundary, then consume the
        // schema graph directly rather than buffering or parsing each node again.
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_json_value(value).map_err(D::Error::custom)
    }
}

fn required_schema_field<T: serde::de::DeserializeOwned>(
    object: &mut serde_json::Map<String, serde_json::Value>,
    name: &'static str,
) -> Result<T, serde_json::Error> {
    use serde::de::Error as _;
    let value = object
        .remove(name)
        .ok_or_else(|| serde_json::Error::missing_field(name))?;
    serde_json::from_value(value)
}

fn optional_schema_field<T: serde::de::DeserializeOwned>(
    object: &mut serde_json::Map<String, serde_json::Value>,
    name: &'static str,
) -> Result<Option<T>, serde_json::Error> {
    object.remove(name).map_or(Ok(None), serde_json::from_value)
}

fn default_schema_field<T: serde::de::DeserializeOwned + Default>(
    object: &mut serde_json::Map<String, serde_json::Value>,
    name: &'static str,
) -> Result<T, serde_json::Error> {
    object
        .remove(name)
        .map_or_else(|| Ok(T::default()), serde_json::from_value)
}

fn schema_map_from_json(
    value: serde_json::Value,
) -> Result<HashMap<String, Schema>, serde_json::Error> {
    use serde::de::Error as _;
    let serde_json::Value::Object(object) = value else {
        return Err(serde_json::Error::custom("expected a map of schemas"));
    };
    object
        .into_iter()
        .map(|(name, value)| Schema::from_json_value(value).map(|schema| (name, schema)))
        .collect()
}

fn schema_list_from_json(value: serde_json::Value) -> Result<Vec<Schema>, serde_json::Error> {
    use serde::de::Error as _;
    let serde_json::Value::Array(values) = value else {
        return Err(serde_json::Error::custom("expected a list of schemas"));
    };
    values.into_iter().map(Schema::from_json_value).collect()
}

/// Only use a typed shape when it can retain the object's keywords and type.
/// In particular, schema keywords without a `type` do not imply that type.
fn has_typed_schema_shape(object: &serde_json::Map<String, serde_json::Value>) -> bool {
    use serde_json::Value;

    // JSON Schema integers include integral decimals and have no machine-size
    // ceiling. Preserve bounds outside the usize-backed typed representation.
    if [
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "minProperties",
        "maxProperties",
    ]
    .iter()
    .any(|keyword| {
        object.get(*keyword).is_some_and(|value| {
            value
                .as_u64()
                .and_then(|number| usize::try_from(number).ok())
                .is_none()
        })
    }) {
        return false;
    }
    let only = |keys: &[&str], constraints: bool| {
        object.keys().all(|key| {
            keys.contains(&key.as_str()) || (constraints && SchemaConstraints::is_keyword(key))
        })
    };
    let schema_type = object.get("type").and_then(Value::as_str);

    if object.contains_key("$ref") {
        return only(&["$ref"], false);
    }
    if let Some(values) = object.get("enum") {
        return schema_type == Some("string")
            && values
                .as_array()
                .is_some_and(|values| values.iter().all(Value::is_string))
            && only(&["type", "enum"], false);
    }
    if object.contains_key("oneOf") {
        return only(&["oneOf"], false);
    }
    if object.contains_key("anyOf") {
        return only(&["anyOf"], false);
    }
    if object.contains_key("allOf") && schema_type != Some("object") {
        return only(&["allOf"], true);
    }
    if object.contains_key("prefixItems") {
        return schema_type == Some("array")
            && object.contains_key("minItems")
            && object.contains_key("maxItems")
            && only(&["type", "prefixItems", "minItems", "maxItems"], false);
    }
    if object.contains_key("items") {
        return schema_type == Some("array")
            && only(&["type", "items", "minItems", "maxItems"], false);
    }
    match schema_type {
        Some("string" | "integer" | "number" | "boolean" | "null") => {
            only(&["type", "format"], true)
        }
        Some("object") => only(
            &[
                "type",
                "title",
                "description",
                "properties",
                "required",
                "additionalProperties",
                "allOf",
            ],
            false,
        ),
        _ => false,
    }
}

fn primitive_schema_from_object(
    mut object: serde_json::Map<String, serde_json::Value>,
) -> Result<PrimitiveSchema, serde_json::Error> {
    Ok(PrimitiveSchema {
        schema_type: required_schema_field(&mut object, "type")?,
        format: optional_schema_field(&mut object, "format")?,
        nullable: default_schema_field(&mut object, "nullable")?,
        constraints: serde_json::from_value(serde_json::Value::Object(object))?,
    })
}

fn all_of_schema_from_object(
    mut object: serde_json::Map<String, serde_json::Value>,
) -> Result<AllOfSchema, serde_json::Error> {
    use serde::de::Error as _;
    let branches = object
        .remove("allOf")
        .ok_or_else(|| serde_json::Error::missing_field("allOf"))?;
    Ok(AllOfSchema {
        all_of: schema_list_from_json(branches)?,
        constraints: serde_json::from_value(serde_json::Value::Object(object))?,
    })
}

/// Visit references only where the 2020-12 vocabularies place schemas. Values
/// of examples, default, enum, const, and unknown extensions are instance data.
/// An embedded $id establishes a different resource and must retain its scope.
fn visit_schema_references(value: &mut serde_json::Value, visitor: &mut impl FnMut(&mut String)) {
    use serde_json::Value;

    let Value::Object(object) = value else { return };
    if object.contains_key("$id") {
        return;
    }
    assert!(
        !object.contains_key("$anchor") && !object.contains_key("$dynamicAnchor"),
        "automatic schema composition requires an explicit $id on the resource root when using $anchor or $dynamicAnchor"
    );
    for keyword in ["$ref", "$dynamicRef"] {
        if let Some(Value::String(reference)) = object.get_mut(keyword) {
            visitor(reference);
        }
    }
    // OpenAPI discriminator mappings contain references or bare component
    // names, not schemas. The visitor changes only local URI fragments.
    if let Some(Value::Object(discriminator)) = object.get_mut("discriminator")
        && let Some(Value::Object(mapping)) = discriminator.get_mut("mapping")
    {
        for value in mapping.values_mut() {
            if let Value::String(reference) = value {
                visitor(reference);
            }
        }
    }
    for keyword in [
        "additionalProperties",
        "unevaluatedProperties",
        "propertyNames",
        "contains",
        "items",
        "not",
        "if",
        "then",
        "else",
        "unevaluatedItems",
        "contentSchema",
    ] {
        if let Some(schema) = object.get_mut(keyword) {
            visit_schema_references(schema, visitor);
        }
    }
    for keyword in ["prefixItems", "allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(schemas)) = object.get_mut(keyword) {
            for schema in schemas {
                visit_schema_references(schema, visitor);
            }
        }
    }
    for keyword in [
        "$defs",
        "properties",
        "patternProperties",
        "dependentSchemas",
    ] {
        if let Some(Value::Object(schemas)) = object.get_mut(keyword) {
            for schema in schemas.values_mut() {
                visit_schema_references(schema, visitor);
            }
        }
    }
}

/// Decode the URI fragment before applying JSON Pointer rules. Plain-name
/// anchors and external/relative document references keep their original URI.
fn local_schema_pointer(reference: &str) -> Option<String> {
    let fragment = if reference.is_empty() {
        ""
    } else {
        reference.strip_prefix('#')?
    };
    let mut decoded = Vec::with_capacity(fragment.len());
    let mut bytes = fragment.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            decoded.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            decoded.push(byte);
        }
    }
    let pointer = String::from_utf8(decoded).ok()?;
    (pointer.is_empty() || pointer.starts_with('/')).then_some(pointer)
}

fn pointer_segment(segment: &str) -> Option<String> {
    let mut decoded = String::with_capacity(segment.len());
    let mut chars = segment.chars();
    while let Some(character) = chars.next() {
        decoded.push(if character == '~' {
            match chars.next()? {
                '0' => '~',
                '1' => '/',
                _ => return None,
            }
        } else {
            character
        });
    }
    Some(decoded)
}

fn local_reference(pointer: &str) -> String {
    use std::fmt::Write as _;
    let mut reference = String::from("#");
    for byte in pointer.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b'$') {
            reference.push(char::from(byte));
        } else {
            write!(reference, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    reference
}

/// Component names have a narrower alphabet than $defs keys. Reserve the
/// escaping prefix too so two distinct keys can never receive the same name.
fn imported_definition_name(name: &str) -> String {
    use std::fmt::Write as _;
    const PREFIX: &str = "__fastapi_definition__";
    if !name.is_empty()
        && !name.starts_with(PREFIX)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
        return name.to_string();
    }
    let mut encoded = String::from(PREFIX);
    for byte in name.bytes() {
        write!(encoded, "{byte:02X}").expect("writing to String cannot fail");
    }
    encoded
}

/// A root-relative reference requires retaining the whole standalone root at
/// an addressable location. Use deterministic content naming, with the normal
/// full-schema collision check in insert_definition before accepting reuse.
fn imported_document_name(value: &serde_json::Value) -> String {
    let bytes = serde_json::to_vec(value).expect("schema is serializable");
    let fingerprint = bytes
        .into_iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
    format!("__fastapi_document__{fingerprint:016x}")
}

/// Definitions attached to the root of a standalone JSON Schema.
///
/// Local references use #/$defs/. OpenAPI generation moves these definitions
/// into components.schemas and uses the corresponding document references.
#[derive(Debug, Clone)]
pub struct DefinitionsSchema {
    /// Recursive model definitions.
    pub definitions: HashMap<String, Schema>,
    /// The document root. Boolean roots are represented through allOf.
    pub schema: Box<Schema>,
}

impl Serialize for DefinitionsSchema {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error as _;

        // Serializing a recursive enum through derive's flatten adapter would
        // instantiate endlessly nested FlatMapSerializer types. Materialize
        // this document boundary using one concrete serializer instead.
        let root = serde_json::to_value(&self.schema).map_err(S::Error::custom)?;
        let mut root = match root {
            serde_json::Value::Object(object) => object,
            serde_json::Value::Bool(value) => {
                serde_json::Map::from_iter([("allOf".into(), serde_json::json!([value]))])
            }
            _ => return Err(S::Error::custom("schema root must be an object or boolean")),
        };
        let mut definitions = match root.remove("$defs") {
            Some(serde_json::Value::Object(definitions)) => definitions,
            None => serde_json::Map::new(),
            Some(_) => return Err(S::Error::custom("$defs must be an object")),
        };
        for (name, schema) in &self.definitions {
            let schema = serde_json::to_value(schema).map_err(S::Error::custom)?;
            if let Some(existing) = definitions.get(name)
                && existing != &schema
            {
                return Err(S::Error::custom(format!("conflicting definition '{name}'")));
            }
            definitions.insert(name.clone(), schema);
        }
        root.insert("$defs".into(), serde_json::Value::Object(definitions));
        serde_json::Value::Object(root).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DefinitionsSchema {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        let mut root = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let definitions = root
            .remove("$defs")
            .ok_or_else(|| D::Error::missing_field("$defs"))?;
        let definitions = schema_map_from_json(definitions).map_err(D::Error::custom)?;
        let schema =
            Schema::from_json_value(serde_json::Value::Object(root)).map_err(D::Error::custom)?;
        Ok(Self {
            definitions,
            schema: Box::new(schema),
        })
    }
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
    fn from_json_value(value: serde_json::Value) -> Result<Self, serde_json::Error> {
        use serde::de::Error as _;
        use serde_json::Value;

        let mut object = match value {
            Value::Bool(value) => return Ok(Self::Boolean(value)),
            Value::Object(object) => object,
            _ => {
                return Err(serde_json::Error::custom(
                    "schema must be an object or boolean",
                ));
            }
        };

        // An identified resource owns its definitions and reference scope. Keep
        // it intact rather than exposing its $defs to the containing document.
        if object.contains_key("$id") {
            return Ok(Self::Raw(object));
        }
        // Each nested schema is decoded from its owned Value directly,
        // preserving full-width numbers without recursive text round trips.
        if let Some(definitions) = object.remove("$defs") {
            return Ok(Self::WithDefinitions(DefinitionsSchema {
                definitions: schema_map_from_json(definitions)?,
                schema: Box::new(Self::from_json_value(Value::Object(object))?),
            }));
        }
        if !has_typed_schema_shape(&object) {
            return Ok(Self::Raw(object));
        }
        if object.contains_key("$ref") {
            return serde_json::from_value(Value::Object(object)).map(Self::Ref);
        }
        if object.contains_key("enum") && object.contains_key("type") {
            return serde_json::from_value(Value::Object(object)).map(Self::Enum);
        }
        if let Some(branches) = object.remove("oneOf") {
            return schema_list_from_json(branches)
                .map(|one_of| Self::OneOf(OneOfSchema { one_of }));
        }
        if let Some(branches) = object.remove("anyOf") {
            return schema_list_from_json(branches)
                .map(|any_of| Self::AnyOf(AnyOfSchema { any_of }));
        }
        if object.contains_key("allOf")
            && object.get("type").and_then(Value::as_str) != Some("object")
        {
            return all_of_schema_from_object(object).map(Self::AllOf);
        }
        if let Some(items) = object.remove("prefixItems") {
            return Ok(Self::Tuple(TupleSchema {
                prefix_items: schema_list_from_json(items)?,
                min_items: required_schema_field(&mut object, "minItems")?,
                max_items: required_schema_field(&mut object, "maxItems")?,
            }));
        }
        if let Some(items) = object.remove("items") {
            return Ok(Self::Array(ArraySchema {
                items: Box::new(Self::from_json_value(items)?),
                min_items: optional_schema_field(&mut object, "minItems")?,
                max_items: optional_schema_field(&mut object, "maxItems")?,
            }));
        }
        if matches!(
            object.get("type").and_then(Value::as_str),
            Some("string" | "integer" | "number" | "boolean" | "null")
        ) {
            return primitive_schema_from_object(object).map(Self::Primitive);
        }

        let properties = object
            .remove("properties")
            .map_or_else(|| Ok(HashMap::new()), schema_map_from_json)?;
        let additional_properties = match object.remove("additionalProperties") {
            None | Some(Value::Null) => None,
            Some(value) => Some(Box::new(Self::from_json_value(value)?)),
        };
        Ok(Self::Object(ObjectSchema {
            title: optional_schema_field(&mut object, "title")?,
            description: optional_schema_field(&mut object, "description")?,
            properties,
            required: default_schema_field(&mut object, "required")?,
            additional_properties,
            all_of: object
                .remove("allOf")
                .map_or_else(|| Ok(Vec::new()), schema_list_from_json)?,
        }))
    }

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

    /// Annotate this schema with a default without changing its constraints.
    ///
    /// References retain their target and receive a sibling annotation. A
    /// boolean schema is wrapped in `allOf` so its acceptance behavior is
    /// unchanged. The value is instance data, including any `$ref` keys it has.
    #[must_use]
    pub fn with_default(self, default: serde_json::Value) -> Self {
        let mut object = match serde_json::to_value(self).expect("schema must serialize") {
            serde_json::Value::Object(object) => object,
            value @ serde_json::Value::Bool(_) => serde_json::Map::from_iter([(
                "allOf".to_string(),
                serde_json::Value::Array(vec![value]),
            )]),
            _ => unreachable!("schemas serialize as objects or booleans"),
        };
        object.insert("default".to_string(), default);
        Self::Raw(object)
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
            all_of: Vec::new(),
        })
    }

    /// Describe alternate input names for object properties.
    ///
    /// Every spelling retains the complete property's schema. A required
    /// property accepts exactly one spelling; an optional property also accepts
    /// none. Supplying two spellings fails even when both values are equal or
    /// null, matching Serde's duplicate-field rejection. Independent groups are
    /// conjoined without enumerating combinations of unrelated fields.
    ///
    /// The result remains an object schema so form composition, discriminator
    /// insertion and parameter inspection can keep using its properties.
    ///
    /// # Panics
    ///
    /// Panics for non-object schemas, unknown canonical names, repeated groups,
    /// or aliases which collide with an existing property. Repeated aliases of
    /// the same property, including its canonical name, are ignored.
    #[must_use]
    pub fn with_property_aliases(mut self, aliases: &[(&str, &[&str])]) -> Self {
        if aliases.is_empty() {
            return self;
        }
        if let Self::WithDefinitions(mut document) = self {
            document.schema = Box::new((*document.schema).with_property_aliases(aliases));
            return Self::WithDefinitions(document);
        }
        let Self::Object(object) = &mut self else {
            panic!("property aliases require an object schema");
        };
        let mut used = HashSet::new();
        for &(canonical, alternatives) in aliases {
            assert!(
                used.insert(canonical),
                "repeated alias group for {canonical}"
            );
            let field = object
                .properties
                .get(canonical)
                .unwrap_or_else(|| panic!("unknown aliased property {canonical}"))
                .clone();
            let mut names = vec![canonical.to_string()];
            for &alias in alternatives {
                if names.iter().any(|name| name == alias) {
                    continue;
                }
                assert!(
                    !object.properties.contains_key(alias),
                    "duplicate serialized field name or input alias: {alias}"
                );
                object.properties.insert(alias.to_string(), field.clone());
                names.push(alias.to_string());
            }
            if names.len() == 1 {
                continue;
            }
            let required = object.required.iter().any(|name| name == canonical);
            object.required.retain(|name| name != canonical);
            let mut choices: Vec<_> = names
                .iter()
                .map(|name| Self::object(HashMap::new(), vec![name.clone()]))
                .collect();
            if !required {
                choices.push(Self::object(
                    names
                        .into_iter()
                        .map(|name| (name, Self::Boolean(false)))
                        .collect(),
                    Vec::new(),
                ));
            }
            object.all_of.push(Self::one_of(choices));
        }
        self
    }

    /// Compose Serde-flattened object fields and object-valued enum alternatives.
    ///
    /// Independent open-object alternatives retain their oneOf/anyOf semantics
    /// inside an allOf. Their properties share the enclosing JSON object.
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
        if matches!(&self, Self::WithDefinitions(_))
            || fields
                .iter()
                .any(|field| matches!(field, Self::WithDefinitions(_)))
        {
            let generator = SchemaGenerator::default();
            let parent = generator.import_schema(self);
            let fields = fields
                .into_iter()
                .map(|schema| generator.import_schema(schema))
                .collect();
            let schema = parent.with_flattened_fields(fields);
            return generator.finish_document(schema);
        }
        // Keep each union intact. Distributing every sibling into every
        // alternative would grow exponentially for independent flattened enums.
        if std::iter::once(&self)
            .chain(&fields)
            .any(|part| matches!(part, Self::OneOf(_) | Self::AnyOf(_) | Self::AllOf(_)))
        {
            let parts: Vec<_> = std::iter::once(self).chain(fields).collect();
            let mut used = HashSet::new();
            for part in &parts {
                // Variants of one field may share a tag. Distinct fields must
                // never claim the same wire key, even in just one alternative.
                let mut names = HashSet::new();
                part.flattened_property_names(&mut names);
                for name in names {
                    assert!(
                        used.insert(name),
                        "duplicate flattened property {name}; implement JsonSchema explicitly"
                    );
                }
            }
            return Self::all_of(parts);
        }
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
            assert!(
                !matches!(&field, Self::Ref(_)),
                "recursive flattened fields require an explicit JsonSchema implementation"
            );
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
            parent.all_of.extend(field.all_of);
        }
        self
    }

    /// Inspect only composition boundaries; property schemas may be arbitrary,
    /// including recursive references to this model.
    fn flattened_property_names<'a>(&'a self, names: &mut HashSet<&'a str>) {
        let branches = match self {
            Self::Object(object) => {
                assert!(
                    !matches!(
                        object.additional_properties.as_deref(),
                        Some(Self::Boolean(false))
                    ),
                    "Serde flatten cannot be combined with deny_unknown_fields"
                );
                assert!(
                    object.additional_properties.is_none(),
                    "a catch-all map combined with flattened alternatives requires an explicit JsonSchema implementation"
                );
                names.extend(object.properties.keys().map(String::as_str));
                for constraint in &object.all_of {
                    constraint.flattened_property_names(names);
                }
                return;
            }
            Self::OneOf(union) => &union.one_of,
            Self::AnyOf(union) => &union.any_of,
            Self::AllOf(intersection) => &intersection.all_of,
            _ => panic!(
                "flattened fields must have object or map schemas; implement JsonSchema explicitly"
            ),
        };
        for branch in branches {
            branch.flattened_property_names(names);
        }
    }

    /// Permit null. Non-primitive schemas use a union with the null schema.
    #[must_use]
    pub fn nullable(mut self) -> Self {
        if let Self::WithDefinitions(mut document) = self {
            document.schema = Box::new((*document.schema).nullable());
            return Self::WithDefinitions(document);
        }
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
        if let Self::WithDefinitions(mut document) = self {
            document.schema = Box::new((*document.schema).with_title(title));
            return Self::WithDefinitions(document);
        }
        if let Schema::Object(ref mut o) = self {
            o.title = Some(title.into());
        }
        self
    }

    /// Set description on this schema (if object).
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        if let Self::WithDefinitions(mut document) = self {
            document.schema = Box::new((*document.schema).with_description(description));
            return Self::WithDefinitions(document);
        }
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
            Self::WithDefinitions(mut document) => {
                document.schema = Box::new((*document.schema).with_constraints(constraints));
                Self::WithDefinitions(document)
            }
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
            Self::WithDefinitions(mut document) => {
                document.schema = Box::new((*document.schema).with_length_bounds(min, max));
                Self::WithDefinitions(document)
            }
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
            Self::WithDefinitions(mut document) => {
                document.schema = Box::new((*document.schema).with_format(format));
                Self::WithDefinitions(document)
            }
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
        let len = items.len();
        Self::tuple_prefix(items, len)
    }

    /// Create a positional array whose trailing elements can be absent.
    /// Every supplied element retains the schema for its position.
    ///
    /// # Panics
    ///
    /// Panics when `required` exceeds the number of item schemas.
    pub fn tuple_prefix(items: Vec<Schema>, required: usize) -> Self {
        let len = items.len();
        assert!(required <= len, "required prefix exceeds tuple length");
        // JSON Schema requires prefixItems to contain at least one schema.
        if items.is_empty() {
            return Self::Array(ArraySchema {
                items: Box::new(Self::Boolean(false)),
                min_items: Some(0),
                max_items: Some(0),
            });
        }
        Schema::Tuple(TupleSchema {
            prefix_items: items,
            min_items: required,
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
            Self::WithDefinitions(mut document) => {
                document.schema = Box::new((*document.schema).with_discriminator(tag, variant));
                Self::WithDefinitions(document)
            }
            Schema::Object(mut object) => {
                assert!(
                    !object.properties.contains_key(tag),
                    "payload field conflicts with the internal Serde tag {tag}"
                );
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
    /// Constraints on the complete object, including alternate-name presence.
    /// Kept alongside `properties` so adding a discriminator or flattening an
    /// object preserves both the field schemas and their relationships.
    #[serde(rename = "allOf", default, skip_serializing_if = "Vec::is_empty")]
    pub all_of: Vec<Schema>,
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
#[derive(Debug, Clone, Serialize)]
pub struct AllOfSchema {
    /// Constraints that must all be satisfied.
    #[serde(rename = "allOf")]
    pub all_of: Vec<Schema>,
    /// Additional validation keywords applied to the complete intersection.
    #[serde(flatten)]
    pub constraints: SchemaConstraints,
}

impl<'de> Deserialize<'de> for AllOfSchema {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let object = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        all_of_schema_from_object(object).map_err(D::Error::custom)
    }
}

/// JSON Schema validation keywords shared by primitives and constrained references.
///
/// Every keyword is optional. Length keywords apply only to their corresponding
/// JSON type, so they do not reject null in an optional field.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchemaConstraints {
    /// Positive divisor of a numeric instance.
    #[serde(
        rename = "multipleOf",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub multiple_of: Option<serde_json::Number>,
    /// Inclusive numeric lower bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum: Option<serde_json::Number>,
    /// Inclusive numeric upper bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<serde_json::Number>,
    /// Exclusive numeric lower bound.
    #[serde(
        rename = "exclusiveMinimum",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub exclusive_minimum: Option<serde_json::Number>,
    /// Exclusive numeric upper bound.
    #[serde(
        rename = "exclusiveMaximum",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub exclusive_maximum: Option<serde_json::Number>,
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
    fn is_keyword(name: &str) -> bool {
        matches!(
            name,
            "multipleOf"
                | "minimum"
                | "maximum"
                | "exclusiveMinimum"
                | "exclusiveMaximum"
                | "minLength"
                | "maxLength"
                | "minItems"
                | "maxItems"
                | "minProperties"
                | "maxProperties"
                | "pattern"
                | "x-validation-pattern"
        )
    }

    fn is_empty(&self) -> bool {
        self.multiple_of.is_none()
            && self.minimum.is_none()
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
            multiple_of,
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
#[derive(Debug, Clone, Serialize)]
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

impl<'de> Deserialize<'de> for PrimitiveSchema {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let object = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        primitive_schema_from_object(object).map_err(D::Error::custom)
    }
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

/// Which direction of a type's Serde representation a schema describes.
///
/// Input schemas describe values accepted by deserialization; output schemas
/// describe values emitted by serialization. A generator keeps one mode for its
/// entire graph, including recursive definitions and nested containers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SchemaMode {
    /// Values accepted from a client.
    #[default]
    Input,
    /// Values returned to a client.
    Output,
}

/// Trait for types that can generate JSON Schema.
pub trait JsonSchema {
    /// Whether an ordinary Serde field of this type can be omitted without a default.
    /// This is independent of whether an explicit JSON null is a valid value.
    const ACCEPTS_MISSING: bool = false;

    /// Generate the default JSON Schema for this type.
    ///
    /// Derived implementations use input mode. Existing manual implementations
    /// retain their explicitly declared schema.
    fn schema() -> Schema;

    /// Generate a standalone schema for values accepted by deserialization.
    #[must_use]
    fn input_schema() -> Schema {
        SchemaGenerator::json_schema_for::<Self>(SchemaMode::Input)
    }

    /// Generate a standalone schema for values emitted by serialization.
    #[must_use]
    fn output_schema() -> Schema {
        SchemaGenerator::json_schema_for::<Self>(SchemaMode::Output)
    }

    /// Generate this type inside a shared schema graph.
    ///
    /// Implementations containing other model types should use
    /// generator.subschema::<T>() for those types. Direction-aware manual
    /// implementations can inspect generator.mode(). The default preserves a
    /// manual implementation's declared schema in both modes and imports its
    /// standalone definitions without reinterpreting their representation.
    ///
    /// # Panics
    ///
    /// Automatic composition requires an explicit `$id` on a resource root
    /// that declares `$anchor` or `$dynamicAnchor`. Identified resources retain
    /// their own reference scope. Conflicting anonymous `$defs` names are also
    /// rejected rather than silently changing one model's contract.
    fn schema_with(generator: &SchemaGenerator) -> Schema {
        generator.import_schema(Self::schema())
    }

    /// Get the schema name for use in `#/components/schemas/`.
    #[must_use]
    fn schema_name() -> Option<&'static str> {
        None
    }
}

/// An explicit, cycle-aware context for one schema graph.
///
/// Ordinary nested models remain inline. A reference is introduced only when
/// visiting a type that is already being expanded. Concrete Rust type names
/// are escaped reversibly, keeping recursive generic instantiations distinct.
/// No global or thread-local generation state is used.
#[derive(Debug)]
pub struct SchemaGenerator {
    reference_prefix: &'static str,
    mode: SchemaMode,
    state: RefCell<GenerationState>,
}

#[derive(Debug, Clone, Copy)]
struct SchemaFactory {
    root: fn(&SchemaGenerator) -> Schema,
    body: fn(&SchemaGenerator) -> Schema,
}

#[derive(Debug, Default)]
struct GenerationState {
    active: HashSet<&'static str>,
    composing: HashSet<&'static str>,
    references: HashMap<&'static str, SchemaFactory>,
    reference_log: Vec<&'static str>,
    definitions: HashMap<String, Schema>,
    definition_log: Vec<String>,
}

enum SchemaVisitKind {
    Model,
    Composition,
}

/// Remove visiting markers on every exit, including a custom implementation's
/// panic. Failed subtrees cannot leave definitions referring to missing models.
struct SchemaVisit<'a> {
    state: &'a RefCell<GenerationState>,
    identity: &'static str,
    kind: SchemaVisitKind,
    references_before: usize,
    definitions_before: usize,
    completed: bool,
}

impl Drop for SchemaVisit<'_> {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        match self.kind {
            SchemaVisitKind::Model => state.active.remove(self.identity),
            SchemaVisitKind::Composition => state.composing.remove(self.identity),
        };
        if !self.completed {
            while state.reference_log.len() > self.references_before {
                if let Some(identity) = state.reference_log.pop() {
                    state.references.remove(identity);
                }
            }
            while state.definition_log.len() > self.definitions_before {
                if let Some(name) = state.definition_log.pop() {
                    state.definitions.remove(&name);
                }
            }
        }
    }
}

impl Default for SchemaGenerator {
    fn default() -> Self {
        Self {
            reference_prefix: "#/$defs/",
            mode: SchemaMode::Input,
            state: RefCell::default(),
        }
    }
}

impl SchemaGenerator {
    /// Generate a standalone input schema whose local references resolve within
    /// the returned document. Nonrecursive models do not acquire a $defs keyword.
    #[must_use]
    pub fn json_schema<T: JsonSchema + ?Sized>() -> Schema {
        Self::json_schema_for::<T>(SchemaMode::Input)
    }

    /// Generate a standalone schema in the selected direction.
    ///
    /// Every nested schema and recursively expanded definition receives this
    /// same mode. No global or thread-local mode is changed.
    #[must_use]
    pub fn json_schema_for<T: JsonSchema + ?Sized>(mode: SchemaMode) -> Schema {
        let generator = Self {
            mode,
            ..Self::default()
        };
        let schema = generator.subschema::<T>();
        generator.finish_document(schema)
    }

    /// Generate input references suitable for an OpenAPI document. Merge the
    /// result of into_schemas() into its components.schemas afterwards.
    #[must_use]
    pub fn for_openapi() -> Self {
        Self::for_openapi_mode(SchemaMode::Input)
    }

    /// Generate an OpenAPI graph in the selected direction.
    ///
    /// Generated recursive definitions have direction-specific names, allowing
    /// input and output graphs for one Rust type to coexist in one document.
    #[must_use]
    pub fn for_openapi_mode(mode: SchemaMode) -> Self {
        Self {
            reference_prefix: "#/components/schemas/",
            mode,
            state: RefCell::default(),
        }
    }

    /// Return the direction shared by every schema in this graph.
    #[must_use]
    pub fn mode(&self) -> SchemaMode {
        self.mode
    }

    /// Expand a model, or reference its definition when this edge is recursive.
    /// No internal borrow is held while invoking user-provided schema code.
    #[must_use]
    pub fn subschema<T: JsonSchema + ?Sized>(&self) -> Schema {
        let identity = std::any::type_name::<T>();
        let (references_before, definitions_before) = {
            let mut state = self.state.borrow_mut();
            if state.active.contains(identity) {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    state.references.entry(identity)
                {
                    entry.insert(SchemaFactory {
                        root: Self::subschema::<T>,
                        body: T::schema_with,
                    });
                    state.reference_log.push(identity);
                }
                return Schema::Ref(RefSchema {
                    reference: format!(
                        "{}{}",
                        self.reference_prefix,
                        definition_name(identity, self.mode)
                    ),
                });
            }
            state.active.insert(identity);
            (state.reference_log.len(), state.definition_log.len())
        };
        let mut visit = SchemaVisit {
            state: &self.state,
            identity,
            kind: SchemaVisitKind::Model,
            references_before,
            definitions_before,
            completed: false,
        };
        let schema = T::schema_with(self);
        visit.completed = true;
        schema
    }

    /// Merge Serde-flattened fields inside this schema graph.
    ///
    /// Generated references at the composition boundary are expanded to their
    /// object shape; recursive properties inside those objects stay references.
    /// This makes finite recursive models independent of the first model visited.
    /// Standalone definitions are imported into this generator's namespace.
    ///
    /// # Panics
    ///
    /// Retains all checks from [`Schema::with_flattened_fields`]. A cycle through
    /// flattened roots that never reaches an object shape is also rejected.
    #[must_use]
    pub fn flattened_schema(&self, parent: Schema, fields: Vec<Schema>) -> Schema {
        let parent = self.flattened_object(parent);
        let fields = fields
            .into_iter()
            .map(|field| self.flattened_object(field))
            .collect();
        parent.with_flattened_fields(fields)
    }

    fn flattened_object(&self, schema: Schema) -> Schema {
        let schema = self.import_schema(schema);
        if let Schema::Ref(reference) = &schema
            && let Some(expanded) =
                self.compose_reference(reference, "recursive flattened fields", |schema| {
                    self.flattened_object(schema)
                })
        {
            return expanded;
        }
        match schema {
            Schema::OneOf(union) => Schema::one_of(
                union
                    .one_of
                    .into_iter()
                    .map(|part| self.flattened_object(part))
                    .collect(),
            ),
            Schema::AnyOf(union) => Schema::any_of(
                union
                    .any_of
                    .into_iter()
                    .map(|part| self.flattened_object(part))
                    .collect(),
            ),
            Schema::AllOf(mut intersection) => {
                intersection.all_of = intersection
                    .all_of
                    .into_iter()
                    .map(|part| self.flattened_object(part))
                    .collect();
                Schema::AllOf(intersection)
            }
            other => other,
        }
    }

    /// Add an internal Serde tag, expanding generated references at the payload
    /// boundary before modifying its object shape. Closed payloads therefore
    /// admit the tag without weakening their remaining additional-property rules.
    /// Recursive object properties remain references to their original models.
    ///
    /// # Panics
    ///
    /// Rejects reference cycles that cannot reach a concrete payload shape.
    #[must_use]
    pub fn tagged_schema(&self, schema: Schema, tag: &str, variant: &str) -> Schema {
        if let Schema::Ref(reference) = &schema
            && let Some(expanded) = self.compose_reference(
                reference,
                "internally tagged recursive newtype payloads",
                |schema| self.tagged_schema(schema, tag, variant),
            )
        {
            return expanded;
        }
        match schema {
            Schema::OneOf(union) => Schema::one_of(
                union
                    .one_of
                    .into_iter()
                    .map(|schema| self.tagged_schema(schema, tag, variant))
                    .collect(),
            ),
            Schema::AnyOf(union) => Schema::any_of(
                union
                    .any_of
                    .into_iter()
                    .map(|schema| self.tagged_schema(schema, tag, variant))
                    .collect(),
            ),
            Schema::AllOf(mut intersection) => {
                intersection.all_of = intersection
                    .all_of
                    .into_iter()
                    .map(|schema| self.tagged_schema(schema, tag, variant))
                    .collect();
                Schema::AllOf(intersection)
            }
            Schema::WithDefinitions(document) => self.tagged_schema(
                self.import_schema(Schema::WithDefinitions(document)),
                tag,
                variant,
            ),
            schema => schema.with_discriminator(tag, variant),
        }
    }

    /// Expand only a generated reference's composition root. The model remains
    /// active, so its nested fields still produce ordinary finite references.
    /// Canonical definitions always use the separate fresh-root factory below.
    fn compose_reference(
        &self,
        reference: &RefSchema,
        description: &str,
        compose: impl FnOnce(Schema) -> Schema,
    ) -> Option<Schema> {
        let name = reference.reference.strip_prefix(self.reference_prefix)?;
        let (identity, factory) = {
            let state = self.state.borrow();
            state.references.iter().find_map(|(&identity, &factory)| {
                (definition_name(identity, self.mode) == name).then_some((identity, factory))
            })?
        };
        let (references_before, definitions_before) = {
            let mut state = self.state.borrow_mut();
            assert!(
                state.composing.insert(identity),
                "{description} without a concrete object boundary require an explicit JsonSchema implementation"
            );
            (state.reference_log.len(), state.definition_log.len())
        };
        let mut visit = SchemaVisit {
            state: &self.state,
            identity,
            kind: SchemaVisitKind::Composition,
            references_before,
            definitions_before,
            completed: false,
        };
        let schema = compose((factory.body)(self));
        visit.completed = true;
        Some(schema)
    }

    /// Consume this graph's definitions for insertion into an OpenAPI document.
    ///
    /// Each cycle target is expanded in a fresh context rooted at that type.
    /// This keeps its definition independent of the route or parent that first
    /// discovered the cycle, including mutually recursive models.
    #[must_use]
    pub fn into_schemas(self) -> HashMap<String, Schema> {
        let state = self.state.into_inner();
        let mut definitions = state.definitions;
        let mut pending: Vec<_> = state.references.into_iter().collect();
        let mut completed = HashSet::new();
        while let Some((identity, factory)) = pending.pop() {
            if !completed.insert(identity) {
                continue;
            }
            let generator = Self {
                reference_prefix: self.reference_prefix,
                mode: self.mode,
                state: RefCell::default(),
            };
            let schema = (factory.root)(&generator);
            let generated = generator.state.into_inner();
            merge_definition(
                &mut definitions,
                definition_name(identity, self.mode),
                schema,
            );
            for (name, definition) in generated.definitions {
                merge_definition(&mut definitions, name, definition);
            }
            pending.extend(generated.references);
        }
        definitions
    }

    fn finish_document(self, schema: Schema) -> Schema {
        let definitions = self.into_schemas();
        if definitions.is_empty() {
            schema
        } else {
            // Serde flatten requires an object. allOf preserves both boolean
            // schemas while leaving a place for the definitions keyword.
            let schema = match schema {
                Schema::Boolean(_) => Schema::all_of(vec![schema]),
                schema => schema,
            };
            Schema::WithDefinitions(DefinitionsSchema {
                definitions,
                schema: Box::new(schema),
            })
        }
    }

    fn insert_definition(&self, name: String, schema: Schema) {
        let mut state = self.state.borrow_mut();
        if !state.definitions.contains_key(&name) {
            state.definition_log.push(name.clone());
        }
        merge_definition(&mut state.definitions, name, schema);
    }

    /// Import a standalone document returned by a manual implementation.
    /// Definitions and pointers share the original resource root; nested $defs
    /// do not introduce a new reference scope. Explicit $id resources keep their
    /// own definitions and URIs, including any nested resource boundaries.
    fn import_schema(&self, schema: Schema) -> Schema {
        if matches!(&schema, Schema::Boolean(_)) {
            return schema;
        }
        let mut value = serde_json::to_value(&schema).expect("schema is serializable");
        if value.get("$id").is_some() {
            return schema;
        }

        let mut needs_root = false;
        visit_schema_references(&mut value, &mut |reference| {
            if let Some(pointer) = local_schema_pointer(reference)
                && !pointer.starts_with("/$defs/")
                && !pointer.starts_with("/components/schemas/")
            {
                needs_root = true;
            }
        });
        if needs_root {
            // Preserve all paths, including nested definitions, under one
            // component. Hoisting only selected nodes would invalidate pointers
            // to the original root or to arbitrary subschemas within it.
            let name = imported_document_name(&value);
            let root = format!("{}{name}", &self.reference_prefix[1..]);
            visit_schema_references(&mut value, &mut |reference| {
                if let Some(pointer) = local_schema_pointer(reference)
                    && !pointer.starts_with("/components/schemas/")
                {
                    *reference = local_reference(&format!("{root}{pointer}"));
                }
            });
            let imported = Schema::from_json_value(value).expect("schema remains representable");
            self.insert_definition(name, imported);
            return Schema::Ref(RefSchema {
                reference: local_reference(&root),
            });
        }

        // Moving root definitions is safe when every local pointer targets one
        // of them. Never promote nested $defs merely because they share a name.
        let definitions = value.as_object_mut().and_then(|object| {
            object
                .get("$defs")
                .is_some_and(serde_json::Value::is_object)
                .then(|| object.remove("$defs").expect("definition map exists"))
        });
        let names: HashMap<_, _> = definitions
            .as_ref()
            .and_then(serde_json::Value::as_object)
            .into_iter()
            .flat_map(|definitions| definitions.keys())
            .map(|name| (name.clone(), imported_definition_name(name)))
            .collect();
        let mut relocate = |reference: &mut String| {
            let Some(pointer) = local_schema_pointer(reference) else {
                return;
            };
            let Some(tail) = pointer.strip_prefix("/$defs/") else {
                return;
            };
            let (name, suffix) = tail
                .find('/')
                .map_or((tail, ""), |index| tail.split_at(index));
            let Some(decoded) = pointer_segment(name) else {
                return;
            };
            // An already-imported reference can pass through this method again
            // during composition. Only rename definitions owned by this root.
            let name = names.get(&decoded).map_or(name, String::as_str);
            *reference = local_reference(&format!("{}{name}{suffix}", &self.reference_prefix[1..]));
        };
        visit_schema_references(&mut value, &mut relocate);
        if let Some(serde_json::Value::Object(definitions)) = definitions {
            for (name, mut definition) in definitions {
                visit_schema_references(&mut definition, &mut relocate);
                let definition =
                    Schema::from_json_value(definition).expect("definition remains representable");
                self.insert_definition(imported_definition_name(&name), definition);
            }
        }
        Schema::from_json_value(value).expect("schema remains representable")
    }
}

fn merge_definition(schemas: &mut HashMap<String, Schema>, name: String, schema: Schema) {
    match schemas.entry(name) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(schema);
        }
        std::collections::hash_map::Entry::Occupied(entry) => {
            assert_eq!(
                serde_json::to_value(entry.get()).expect("schema is serializable"),
                serde_json::to_value(schema).expect("schema is serializable"),
                "conflicting recursive schema definition '{}'",
                entry.key()
            );
        }
    }
}

/// Escape every non-alphanumeric byte, including underscores. The result is a
/// valid component key and a JSON Pointer segment without lossy sanitization.
/// The output prefix contains a double underscore after the common prefix;
/// escaped identities cannot contain that sequence because every underscore
/// is followed by two uppercase hexadecimal digits.
fn definition_name(identity: &str, mode: SchemaMode) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut name = String::from(match mode {
        SchemaMode::Input => "__fastapi_",
        SchemaMode::Output => "__fastapi_output__",
    });
    for byte in identity.bytes() {
        if byte.is_ascii_alphanumeric() {
            name.push(char::from(byte));
        } else {
            name.push('_');
            name.push(char::from(HEX[usize::from(byte >> 4)]));
            name.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    name
}

// Implement for primitive types
impl JsonSchema for char {
    fn schema() -> Schema {
        Schema::string().with_length_bounds(Some(1), Some(1))
    }
}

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

impl JsonSchema for str {
    fn schema() -> Schema {
        Schema::string()
    }
}

impl<T: JsonSchema + ?Sized> JsonSchema for &T {
    const ACCEPTS_MISSING: bool = T::ACCEPTS_MISSING;

    fn schema() -> Schema {
        T::schema()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        generator.subschema::<T>()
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

impl<K, T: JsonSchema, S: std::hash::BuildHasher> JsonSchema for HashMap<K, T, S> {
    fn schema() -> Schema {
        SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        Schema::Object(ObjectSchema {
            additional_properties: Some(Box::new(generator.subschema::<T>())),
            ..ObjectSchema::default()
        })
    }
}

impl<K, T: JsonSchema> JsonSchema for std::collections::BTreeMap<K, T> {
    fn schema() -> Schema {
        SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        <HashMap<String, T>>::schema_with(generator)
    }
}

impl<T: JsonSchema> JsonSchema for Option<T> {
    const ACCEPTS_MISSING: bool = true;

    fn schema() -> Schema {
        SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        generator.subschema::<T>().nullable()
    }
}

impl<T: JsonSchema + ?Sized> JsonSchema for Box<T> {
    const ACCEPTS_MISSING: bool = T::ACCEPTS_MISSING;

    fn schema() -> Schema {
        SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        generator.subschema::<T>()
    }
}

impl<T: JsonSchema> JsonSchema for Vec<T> {
    fn schema() -> Schema {
        SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        Schema::array(generator.subschema::<T>())
    }
}

impl<T: JsonSchema, const N: usize> JsonSchema for [T; N] {
    fn schema() -> Schema {
        SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &SchemaGenerator) -> Schema {
        Schema::Array(ArraySchema {
            items: Box::new(generator.subschema::<T>()),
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
                SchemaGenerator::json_schema::<Self>()
            }

            fn schema_with(generator: &SchemaGenerator) -> Schema {
                Schema::tuple(vec![generator.subschema::<$first>(), $(generator.subschema::<$rest>()),*])
            }
        }
        tuple_schemas!($($rest),*);
    };
}

tuple_schemas!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P);

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct ManualNode {
        name: String,
        children: Vec<ManualNode>,
    }

    impl JsonSchema for ManualNode {
        fn schema() -> Schema {
            SchemaGenerator::json_schema::<Self>()
        }

        fn schema_with(generator: &SchemaGenerator) -> Schema {
            Schema::object(
                HashMap::from([
                    ("name".into(), Schema::string()),
                    (
                        "children".into(),
                        Schema::array(generator.subschema::<Self>()),
                    ),
                ]),
                vec!["name".into(), "children".into()],
            )
        }
    }

    #[test]
    fn defaults_preserve_constraints_references_and_boolean_schema_meaning() {
        let cases = [
            Schema::integer(Some("uint64")).with_constraints(SchemaConstraints {
                minimum: Some(serde_json::Number::from(2)),
                ..SchemaConstraints::default()
            }),
            Schema::reference("Model"),
            Schema::Boolean(true),
            Schema::Boolean(false),
        ];
        for schema in cases {
            let original = serde_json::to_value(&schema).unwrap();
            let annotated =
                serde_json::to_value(schema.with_default(serde_json::json!(4))).unwrap();
            assert_eq!(annotated["default"], 4);
            if original.is_boolean() {
                assert_eq!(annotated["allOf"], serde_json::json!([original]));
            } else {
                let mut expected = original.as_object().unwrap().clone();
                expected.insert("default".into(), serde_json::json!(4));
                assert_eq!(annotated, serde_json::Value::Object(expected));
            }
            let decoded: Schema = serde_json::from_value(annotated.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), annotated);
        }
    }

    #[test]
    fn default_instance_data_does_not_change_recursive_reference_scope() {
        let default = serde_json::json!({
            "name": "root",
            "children": [],
            "$ref": "#/instance-data",
            "properties": {"$ref": "also-instance-data"}
        });
        let schema = ManualNode::schema().with_default(default.clone());
        let generator = SchemaGenerator::for_openapi_mode(SchemaMode::Input);
        let schema = generator.import_schema(schema);
        let value = serde_json::to_value(schema).unwrap();
        assert_eq!(value["default"], default);
        let definitions = generator.into_schemas();
        assert!(!definitions.is_empty());
        let mut contract = value.clone();
        contract.as_object_mut().unwrap().remove("default");
        let document = serde_json::json!({
            "schema": contract,
            "components": {"schemas": definitions}
        });
        assert_local_references(&document, &document);
    }

    fn assert_local_references(document: &serde_json::Value, value: &serde_json::Value) {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(reference) = object.get("$ref").and_then(serde_json::Value::as_str)
                    && let Some(pointer) = reference.strip_prefix('#')
                {
                    assert!(
                        document.pointer(pointer).is_some(),
                        "unresolved {reference}"
                    );
                }
                for value in object.values() {
                    assert_local_references(document, value);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    assert_local_references(document, value);
                }
            }
            _ => {}
        }
    }

    fn assert_no_nested_definitions(value: &serde_json::Value, root: bool) {
        match value {
            serde_json::Value::Object(object) => {
                assert!(
                    root || !object.contains_key("$defs"),
                    "nested definitions: {value}"
                );
                for value in object.values() {
                    assert_no_nested_definitions(value, false);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    assert_no_nested_definitions(value, false);
                }
            }
            _ => {}
        }
    }

    #[derive(Serialize, Deserialize)]
    struct DirectionalNode {
        #[serde(rename(deserialize = "input_name", serialize = "output_name"))]
        name: String,
        children: Vec<DirectionalNode>,
    }

    impl JsonSchema for DirectionalNode {
        fn schema() -> Schema {
            SchemaGenerator::json_schema::<Self>()
        }

        fn schema_with(generator: &SchemaGenerator) -> Schema {
            let name = match generator.mode() {
                SchemaMode::Input => "input_name",
                SchemaMode::Output => "output_name",
            };
            Schema::object(
                HashMap::from([
                    (name.into(), Schema::string()),
                    (
                        "children".into(),
                        generator.subschema::<Vec<DirectionalNode>>(),
                    ),
                ]),
                vec![name.into(), "children".into()],
            )
        }
    }

    #[test]
    fn directional_standalone_schemas_follow_nested_serde_values() {
        let input = serde_json::json!({
            "input_name": "parent",
            "children": [{"input_name": "child", "children": []}],
        });
        let node: DirectionalNode = serde_json::from_value(input).unwrap();
        let output = serde_json::to_value(node).unwrap();
        assert_eq!(
            output,
            serde_json::json!({
                "output_name": "parent",
                "children": [{"output_name": "child", "children": []}],
            })
        );
        assert!(serde_json::from_value::<DirectionalNode>(output).is_err());

        let input = serde_json::to_value(DirectionalNode::input_schema()).unwrap();
        let output = serde_json::to_value(DirectionalNode::output_schema()).unwrap();
        assert_eq!(
            input,
            serde_json::to_value(DirectionalNode::schema()).unwrap()
        );
        for (schema, name, other) in [
            (&input, "input_name", "output_name"),
            (&output, "output_name", "input_name"),
        ] {
            assert_eq!(schema["properties"][name]["type"], "string");
            assert!(schema["properties"].get(other).is_none());
            assert_local_references(schema, schema);
            assert_no_nested_definitions(schema, true);
            let child = schema["properties"]["children"]["items"]["$ref"]
                .as_str()
                .unwrap();
            let target = schema.pointer(child.strip_prefix('#').unwrap()).unwrap();
            assert_eq!(target["properties"][name]["type"], "string");
            assert!(target["properties"].get(other).is_none());
            let decoded: Schema = serde_json::from_value(schema.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), *schema);
        }
        assert_ne!(
            input["properties"]["children"]["items"]["$ref"],
            output["properties"]["children"]["items"]["$ref"]
        );
    }

    #[test]
    fn recursive_input_and_output_components_coexist_without_collisions() {
        let input_generator = SchemaGenerator::for_openapi();
        let output_generator = SchemaGenerator::for_openapi_mode(SchemaMode::Output);
        assert_eq!(input_generator.mode(), SchemaMode::Input);
        assert_eq!(output_generator.mode(), SchemaMode::Output);
        let input = input_generator.subschema::<DirectionalNode>();
        let output = output_generator.subschema::<DirectionalNode>();
        let mut components = input_generator.into_schemas();
        for (name, schema) in output_generator.into_schemas() {
            assert!(components.insert(name, schema).is_none());
        }
        assert_eq!(components.len(), 2);
        let document = serde_json::json!({
            "input": input,
            "output": output,
            "components": {"schemas": components},
        });
        assert_local_references(&document, &document);
        assert_no_nested_definitions(&document, false);
        for (direction, name) in [("input", "input_name"), ("output", "output_name")] {
            let reference = document[direction]["properties"]["children"]["items"]["$ref"]
                .as_str()
                .unwrap();
            let target = document
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap();
            assert_eq!(target["properties"][name]["type"], "string");
        }

        // Constructing an output graph must not affect subsequent default input
        // generation, including when a caller retains several generators.
        let again = SchemaGenerator::json_schema::<DirectionalNode>();
        assert_eq!(
            serde_json::to_value(again).unwrap(),
            serde_json::to_value(DirectionalNode::input_schema()).unwrap()
        );
    }

    struct DirectionalLeft;
    struct DirectionalRight;

    impl JsonSchema for DirectionalLeft {
        fn schema() -> Schema {
            SchemaGenerator::json_schema::<Self>()
        }

        fn schema_with(generator: &SchemaGenerator) -> Schema {
            let name = match generator.mode() {
                SchemaMode::Input => "right_input",
                SchemaMode::Output => "right_output",
            };
            Schema::object(
                HashMap::from([(name.into(), generator.subschema::<DirectionalRight>())]),
                vec![name.into()],
            )
        }
    }

    impl JsonSchema for DirectionalRight {
        fn schema() -> Schema {
            SchemaGenerator::json_schema::<Self>()
        }

        fn schema_with(generator: &SchemaGenerator) -> Schema {
            let name = match generator.mode() {
                SchemaMode::Input => "left_input",
                SchemaMode::Output => "left_output",
            };
            Schema::object(
                HashMap::from([(
                    name.into(),
                    generator.subschema::<Option<DirectionalLeft>>(),
                )]),
                vec![name.into()],
            )
        }
    }

    #[test]
    fn regenerated_mutual_recursion_and_containers_retain_output_mode() {
        for schema in [
            SchemaGenerator::json_schema_for::<DirectionalLeft>(SchemaMode::Output),
            SchemaGenerator::json_schema_for::<DirectionalRight>(SchemaMode::Output),
            SchemaGenerator::json_schema_for::<Option<Vec<Box<DirectionalLeft>>>>(
                SchemaMode::Output,
            ),
            SchemaGenerator::json_schema_for::<HashMap<String, DirectionalLeft>>(
                SchemaMode::Output,
            ),
            SchemaGenerator::json_schema_for::<[DirectionalLeft; 2]>(SchemaMode::Output),
            SchemaGenerator::json_schema_for::<(DirectionalLeft, DirectionalRight)>(
                SchemaMode::Output,
            ),
        ] {
            let document = serde_json::to_value(schema).unwrap();
            assert_local_references(&document, &document);
            assert_no_nested_definitions(&document, true);
            let definitions = document["$defs"].as_object().unwrap();
            assert!(!definitions.is_empty());
            for (name, definition) in definitions {
                assert!(name.starts_with("__fastapi_output__"));
                let fields = definition["properties"].as_object().unwrap();
                assert_eq!(fields.len(), 1);
                let field = fields.keys().next().unwrap();
                assert!(field == "left_output" || field == "right_output");
            }
        }
    }

    struct DeclaredOutputWrapper;

    impl JsonSchema for DeclaredOutputWrapper {
        fn schema() -> Schema {
            DirectionalNode::output_schema()
        }
    }

    #[test]
    fn manual_standalone_imports_preserve_their_declared_direction() {
        // A legacy manual schema can explicitly describe an output contract.
        // Its imported definitions must retain that contract even when composed
        // into a separate input graph.
        let generator = SchemaGenerator::for_openapi();
        let explicit_output = generator.subschema::<DeclaredOutputWrapper>();
        let input = generator.subschema::<DirectionalNode>();
        let document = serde_json::json!({
            "declared": explicit_output,
            "input": input,
            "components": {"schemas": generator.into_schemas()},
        });
        assert_local_references(&document, &document);
        assert_eq!(
            document["components"]["schemas"].as_object().unwrap().len(),
            2
        );
        for (root, name) in [("declared", "output_name"), ("input", "input_name")] {
            let reference = document[root]["properties"]["children"]["items"]["$ref"]
                .as_str()
                .unwrap();
            let target = document
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap();
            assert_eq!(target["properties"][name]["type"], "string");
        }
    }

    #[test]
    fn direction_namespaces_cannot_alias_escaped_rust_identities() {
        let identities = [
            "Node",
            "output_Node",
            "output::Node<u8>",
            "__fastapi_output_Node",
            "output_3ANode",
        ];
        let mut names = HashSet::new();
        for identity in identities {
            assert!(names.insert(definition_name(identity, SchemaMode::Input)));
            assert!(names.insert(definition_name(identity, SchemaMode::Output)));
        }
        assert_eq!(names.len(), identities.len() * 2);
    }

    #[test]
    fn recursive_manual_schema_is_self_contained_and_round_trips() {
        let schema = serde_json::to_value(ManualNode::schema()).unwrap();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["children"]["type"], "array");
        assert_eq!(schema["$defs"].as_object().unwrap().len(), 1);
        assert_local_references(&schema, &schema);
        assert_no_nested_definitions(&schema, true);
        let decoded: Schema = serde_json::from_value(schema.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), schema);
        assert!(
            serde_json::to_value(String::schema())
                .unwrap()
                .get("$defs")
                .is_none()
        );
    }

    #[test]
    fn recursive_collection_roots_keep_definitions_at_the_document_root() {
        for schema in [
            <Option<Vec<Box<ManualNode>>>>::schema(),
            <HashMap<String, ManualNode>>::schema(),
            <std::collections::BTreeMap<String, ManualNode>>::schema(),
            <[ManualNode; 2]>::schema(),
            <(bool, Box<ManualNode>)>::schema(),
        ] {
            let schema = serde_json::to_value(schema).unwrap();
            assert_local_references(&schema, &schema);
            assert_no_nested_definitions(&schema, true);
            assert_eq!(schema["$defs"].as_object().unwrap().len(), 1);
        }
    }

    struct StandaloneWrapper;

    impl JsonSchema for StandaloneWrapper {
        fn schema() -> Schema {
            ManualNode::schema().nullable()
        }
    }

    struct ContextOnly;

    impl JsonSchema for ContextOnly {
        fn schema() -> Schema {
            panic!("generation must use the context-aware override");
        }

        fn schema_with(generator: &SchemaGenerator) -> Schema {
            generator.subschema::<StandaloneWrapper>()
        }
    }

    #[test]
    fn custom_hooks_import_standalone_definitions_into_openapi() {
        let generator = SchemaGenerator::for_openapi();
        let schema = generator.subschema::<ContextOnly>();
        let document = serde_json::json!({
            "schema": schema,
            "components": {"schemas": generator.into_schemas()},
        });
        assert_local_references(&document, &document);
        assert_no_nested_definitions(&document, false);
        assert_eq!(document["schema"]["anyOf"][0]["type"], "object");
        assert_eq!(document["schema"]["anyOf"][1]["type"], "null");
        let reference = document["schema"]["anyOf"][0]["properties"]["children"]["items"]["$ref"]
            .as_str()
            .unwrap();
        assert!(reference.starts_with("#/components/schemas/"));
    }

    struct AbandonedDefinition;

    impl JsonSchema for AbandonedDefinition {
        fn schema() -> Schema {
            Schema::WithDefinitions(DefinitionsSchema {
                definitions: HashMap::from([("abandoned".into(), Schema::string())]),
                schema: Box::new(Schema::Ref(RefSchema {
                    reference: "#/$defs/abandoned".into(),
                })),
            })
        }
    }

    struct PanicsAfterReferences;

    impl JsonSchema for PanicsAfterReferences {
        fn schema() -> Schema {
            SchemaGenerator::json_schema::<Self>()
        }

        fn schema_with(generator: &SchemaGenerator) -> Schema {
            let _ = generator.subschema::<Self>();
            let _ = generator.subschema::<AbandonedDefinition>();
            panic!("expected schema construction failure");
        }
    }

    #[test]
    fn schema_panic_rolls_back_failed_subtrees_and_preserves_completed_siblings() {
        for mode in [SchemaMode::Input, SchemaMode::Output] {
            let generator = SchemaGenerator::for_openapi_mode(mode);
            let sibling = generator.subschema::<ManualNode>();
            for _ in 0..2 {
                assert!(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        generator.subschema::<PanicsAfterReferences>()
                    }))
                    .is_err()
                );
            }
            let definitions = generator.into_schemas();
            assert_eq!(definitions.len(), 1);
            assert!(!definitions.contains_key("abandoned"));
            assert!(!definitions.contains_key(&definition_name(
                std::any::type_name::<PanicsAfterReferences>(),
                mode,
            )));
            let document = serde_json::json!({
                "schema": sibling,
                "components": {"schemas": definitions},
            });
            assert_local_references(&document, &document);
        }
    }

    #[test]
    fn recursive_definition_names_do_not_conflate_qualified_or_generic_types() {
        let names: HashSet<_> = [
            "left::Node<u8>",
            "left::Node<u16>",
            "right::Node<u8>",
            "left_3A_3ANode<u8>",
            "left::Node<[u8; 2]>",
        ]
        .into_iter()
        .map(|identity| definition_name(identity, SchemaMode::Input))
        .collect();
        assert_eq!(names.len(), 5);
        assert!(names.iter().all(|name| {
            name.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        }));
    }

    #[test]
    fn recursive_schema_modifiers_and_flatten_keep_definition_scope() {
        let schema = ManualNode::schema()
            .with_title("Tree")
            .with_description("Nested nodes")
            .with_format("custom")
            .with_length_bounds(Some(1), None)
            .with_constraints(SchemaConstraints {
                max_properties: Some(4),
                ..SchemaConstraints::default()
            })
            .nullable();
        let schema = serde_json::to_value(schema).unwrap();
        assert_local_references(&schema, &schema);
        assert_no_nested_definitions(&schema, true);
        assert_eq!(schema["anyOf"][1]["type"], "null");

        let flattened = Schema::object(HashMap::new(), Vec::new())
            .with_flattened_fields(vec![ManualNode::schema()]);
        let flattened = serde_json::to_value(flattened).unwrap();
        assert_eq!(flattened["properties"]["name"]["type"], "string");
        assert_local_references(&flattened, &flattened);
        assert_no_nested_definitions(&flattened, true);

        let tagged =
            serde_json::to_value(ManualNode::schema().with_discriminator("kind", "node")).unwrap();
        assert_eq!(
            tagged["properties"]["kind"]["enum"],
            serde_json::json!(["node"])
        );
        assert_local_references(&tagged, &tagged);
        assert_no_nested_definitions(&tagged, true);
    }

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
                    minimum: serde_json::Number::from_f64(-2.0),
                    exclusive_minimum: serde_json::Number::from_f64(-1.0),
                    maximum: serde_json::Number::from_f64(2.0),
                    exclusive_maximum: serde_json::Number::from_f64(1.0),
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
                    exclusive_minimum: serde_json::Number::from_f64(0.0),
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
                minimum: serde_json::Number::from_f64(1.0),
                ..SchemaConstraints::default()
            })
            .with_constraints(SchemaConstraints {
                minimum: serde_json::Number::from_f64(2.0),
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
