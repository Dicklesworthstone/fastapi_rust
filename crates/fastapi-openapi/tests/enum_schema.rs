//! Integration tests for enum-like schema generation (manual construction).
//!
//! Note: `#[derive(JsonSchema)]` lives in `fastapi-macros`, which depends on this crate.
//! Keeping macro-derive tests here creates a dependency cycle. These tests validate
//! the underlying schema types and serialization behavior instead.

use fastapi_openapi::{EnumSchema, OneOfSchema, Schema, SchemaType};

#[test]
fn enum_schema_serializes_as_string_enum() {
    let schema = Schema::Enum(EnumSchema {
        schema_type: SchemaType::String,
        enum_values: vec!["Red".to_string(), "Green".to_string(), "Blue".to_string()],
    });

    let json = serde_json::to_string(&schema).unwrap();
    assert!(json.contains(r#""type":"string""#), "{json}");
    assert!(json.contains(r#""enum""#), "{json}");
    assert!(json.contains(r#""Red""#), "{json}");
    assert!(json.contains(r#""Green""#), "{json}");
    assert!(json.contains(r#""Blue""#), "{json}");
}

#[test]
fn oneof_schema_serializes() {
    let schema = Schema::OneOf(OneOfSchema {
        one_of: vec![Schema::reference("Int"), Schema::reference("Text")],
    });

    let json = serde_json::to_string(&schema).unwrap();
    assert!(json.contains(r#""oneOf""#), "{json}");
    assert!(json.contains(r"#/components/schemas/Int"), "{json}");
    assert!(json.contains(r"#/components/schemas/Text"), "{json}");
}

#[test]
fn tuple_schema_retains_positions_and_length_after_round_trip() {
    let schema = Schema::tuple(vec![Schema::integer(None), Schema::string()]);
    let json = serde_json::to_value(schema).unwrap();
    assert_eq!(json["type"], "array");
    assert_eq!(json["prefixItems"][0]["type"], "integer");
    assert_eq!(json["prefixItems"][1]["type"], "string");
    assert_eq!(json["minItems"], 2);
    assert_eq!(json["maxItems"], 2);
    let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
    assert!(matches!(&decoded, Schema::Tuple(_)));
    assert_eq!(serde_json::to_value(decoded).unwrap(), json);
}

#[test]
fn tagged_reference_preserves_payload_and_discriminator_constraints() {
    let schema = Schema::reference("Payload").with_discriminator("kind", "record");
    let json = serde_json::to_value(schema).unwrap();
    assert_eq!(json["allOf"][0]["$ref"], "#/components/schemas/Payload");
    assert_eq!(
        json["allOf"][1]["properties"]["kind"]["enum"],
        serde_json::json!(["record"])
    );
    assert_eq!(json["allOf"][1]["required"], serde_json::json!(["kind"]));
    let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
    assert!(matches!(&decoded, Schema::AllOf(_)));
    assert_eq!(serde_json::to_value(decoded).unwrap(), json);
}
