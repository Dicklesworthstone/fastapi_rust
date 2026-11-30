//! Real Serde wire formats and their derived schemas, independent of the HTTP runtime.

use fastapi_macros::JsonSchema;
use fastapi_openapi::JsonSchema as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ExternalMessage {
    NoContent,
    #[serde(rename = "message")]
    Text(String),
    Pair(u32, String),
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
enum ClosedUntaggedPayload {
    Record { id: u32 },
    Empty {},
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum NestedInternalMessage {
    External(ExternalMessage),
    Untagged(ClosedUntaggedPayload),
}

fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug>(
    value: T,
    expected: &Value,
) {
    assert_eq!(
        serde_json::from_value::<T>(expected.clone()).unwrap(),
        value
    );
    assert_eq!(&serde_json::to_value(value).unwrap(), expected);
}

#[test]
fn serde_enum_schema_internal_newtype_merges_tags_into_nested_enum_branches() {
    round_trip(
        NestedInternalMessage::External(ExternalMessage::NoContent),
        &json!({"kind": "external", "no_content": null}),
    );
    round_trip(
        NestedInternalMessage::External(ExternalMessage::Text("hello".into())),
        &json!({"kind": "external", "message": "hello"}),
    );
    round_trip(
        NestedInternalMessage::External(ExternalMessage::Pair(7, "seven".into())),
        &json!({"kind": "external", "pair": [7, "seven"]}),
    );
    round_trip(
        NestedInternalMessage::Untagged(ClosedUntaggedPayload::Record { id: 7 }),
        &json!({"kind": "untagged", "id": 7}),
    );
    round_trip(
        NestedInternalMessage::Untagged(ClosedUntaggedPayload::Empty {}),
        &json!({"kind": "untagged"}),
    );

    let schema = serde_json::to_value(NestedInternalMessage::schema()).unwrap();
    let external = &schema["oneOf"][0]["oneOf"];
    assert_eq!(
        external[0]["oneOf"][0],
        json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["external"]},
                "no_content": {"type": "null"}
            },
            "required": ["no_content", "kind"],
            "additionalProperties": false
        })
    );
    assert_eq!(external[1]["properties"]["message"]["type"], "string");
    assert_eq!(
        external[1]["properties"]["kind"]["enum"],
        json!(["external"])
    );
    assert_eq!(external[1]["additionalProperties"], false);
    assert_eq!(
        external[2]["properties"]["pair"]["prefixItems"][1]["type"],
        "string"
    );

    let untagged = &schema["oneOf"][1]["anyOf"];
    assert_eq!(untagged[0]["properties"]["id"]["type"], "integer");
    assert_eq!(
        untagged[0]["properties"]["kind"]["enum"],
        json!(["untagged"])
    );
    assert_eq!(untagged[0]["required"], json!(["id", "kind"]));
    assert_eq!(untagged[0]["additionalProperties"], false);
    assert_eq!(
        untagged[1]["properties"]["kind"]["enum"],
        json!(["untagged"])
    );
    assert_eq!(untagged[1]["required"], json!(["kind"]));
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
struct RecursiveTree<T> {
    value: T,
    children: Vec<RecursiveTree<T>>,
    next: Option<Box<RecursiveTree<T>>>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
struct RecursiveLeft<T> {
    value: T,
    children: Vec<RecursiveLeft<T>>,
    right: Option<Box<RecursiveRight<T>>>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
struct RecursiveRight<T> {
    left: Option<Box<RecursiveLeft<T>>>,
}

fn assert_local_references(document: &Value, value: &Value) {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                let pointer = reference.strip_prefix('#').expect("local model reference");
                assert!(
                    document.pointer(pointer).is_some(),
                    "unresolved {reference}"
                );
            }
            for value in object.values() {
                assert_local_references(document, value);
            }
        }
        Value::Array(values) => {
            for value in values {
                assert_local_references(document, value);
            }
        }
        _ => {}
    }
}

#[test]
fn recursive_derive_preserves_generic_types_and_resolves_standalone_references() {
    let number = serde_json::to_value(RecursiveTree::<u32>::schema()).unwrap();
    let text = serde_json::to_value(RecursiveTree::<String>::schema()).unwrap();
    assert_eq!(number["properties"]["value"]["type"], "integer");
    assert_eq!(text["properties"]["value"]["type"], "string");
    assert_ne!(
        number["properties"]["children"]["items"]["$ref"],
        text["properties"]["children"]["items"]["$ref"]
    );
    for schema in [
        number,
        text,
        serde_json::to_value(RecursiveLeft::<u32>::schema()).unwrap(),
        serde_json::to_value(RecursiveRight::<String>::schema()).unwrap(),
        serde_json::to_value(<Option<Vec<Box<RecursiveTree<u32>>>>>::schema()).unwrap(),
    ] {
        assert!(schema["$defs"].is_object());
        assert_local_references(&schema, &schema);
        let decoded: fastapi_openapi::Schema = serde_json::from_value(schema.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), schema);
    }
    round_trip(
        RecursiveTree {
            value: 1_u32,
            children: vec![RecursiveTree {
                value: 2,
                children: vec![],
                next: None,
            }],
            next: None,
        },
        &json!({"value":1,"children":[{"value":2,"children":[],"next":null}],"next":null}),
    );
}

fn recursive_components(reverse: bool) -> Value {
    let generator = fastapi_openapi::SchemaGenerator::for_openapi();
    if reverse {
        let _ = generator.subschema::<RecursiveRight<u32>>();
        let _ = generator.subschema::<RecursiveLeft<u32>>();
    } else {
        let _ = generator.subschema::<RecursiveLeft<u32>>();
        let _ = generator.subschema::<RecursiveRight<u32>>();
    }
    serde_json::json!({"components":{"schemas":generator.into_schemas()}})
}

#[test]
fn mutually_recursive_derive_definitions_are_canonical_across_roots() {
    let first = recursive_components(false);
    assert_eq!(first, recursive_components(true));
    assert_local_references(&first, &first);

    let left = fastapi_openapi::SchemaGenerator::for_openapi();
    let _ = left.subschema::<RecursiveLeft<u32>>();
    let right = fastapi_openapi::SchemaGenerator::for_openapi();
    let _ = right.subschema::<RecursiveRight<u32>>();
    let left = left.into_schemas();
    let right = right.into_schemas();
    let mut compared = 0;
    for (name, schema) in left {
        if let Some(other) = right.get(&name) {
            assert_eq!(
                serde_json::to_value(schema).unwrap(),
                serde_json::to_value(other).unwrap()
            );
            compared += 1;
        }
    }
    assert!(
        compared > 0,
        "the shared recursive model must have one definition"
    );
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind")]
enum RecursiveExpression {
    Literal { value: i64 },
    Sum { items: Vec<RecursiveExpression> },
}

#[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
struct RecursiveLists(Vec<RecursiveLists>);

#[test]
fn recursive_enum_fields_and_transparent_wrappers_retain_their_wire_shapes() {
    let expression = serde_json::to_value(RecursiveExpression::schema()).unwrap();
    assert!(expression["oneOf"].is_array());
    assert_local_references(&expression, &expression);
    let lists = serde_json::to_value(RecursiveLists::schema()).unwrap();
    assert_eq!(lists["type"], "array");
    assert_local_references(&lists, &lists);
    round_trip(
        RecursiveExpression::Sum {
            items: vec![RecursiveExpression::Literal { value: 4 }],
        },
        &json!({"kind":"Sum","items":[{"kind":"Literal","value":4}]}),
    );
    round_trip(RecursiveLists(vec![RecursiveLists(vec![])]), &json!([[]]));
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct RecursiveFlatten {
    #[serde(flatten)]
    inner: Box<RecursiveFlatten>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind")]
enum RecursiveNewtype {
    Branch(ClosedBranch),
    Leaf,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClosedBranch {
    child: Option<Box<RecursiveNewtype>>,
}

#[test]
fn ambiguous_recursive_composition_is_rejected_with_the_intended_diagnostic() {
    let body = json!({"child":{"kind":"Branch","child":{"kind":"Leaf"}}});
    let decoded: ClosedBranch = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), body);
    for (build, expected) in [
        (
            RecursiveFlatten::schema as fn() -> fastapi_openapi::Schema,
            "recursive flattened fields",
        ),
        (
            ClosedBranch::schema,
            "internally tagged recursive newtype payloads",
        ),
    ] {
        let error = std::panic::catch_unwind(build).expect_err("ambiguous recursive schema");
        let message = error
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| error.downcast_ref::<&str>().copied())
            .unwrap();
        assert!(message.contains(expected), "{message}");
    }
}

mod custom_codecs {
    use super::*;

    #[derive(Clone, JsonSchema, Serialize, Deserialize)]
    #[serde(from = "Vec<String>", into = "Vec<String>")]
    #[schema(value_type = Vec<String>)]
    struct Joined(String);

    impl From<Vec<String>> for Joined {
        fn from(parts: Vec<String>) -> Self {
            Self(parts.join(","))
        }
    }

    impl From<Joined> for Vec<String> {
        fn from(joined: Joined) -> Self {
            joined.0.split(',').map(str::to_string).collect()
        }
    }

    #[test]
    fn whole_model_conversion_publishes_its_wire_contract() {
        let value = json!(["left", "right"]);
        let joined: Joined = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(joined.0, "left,right");
        assert_eq!(serde_json::to_value(joined).unwrap(), value);
        assert_eq!(
            serde_json::to_value(Joined::schema()).unwrap(),
            json!({"type":"array", "items":{"type":"string"}})
        );
    }

    fn decode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|s| s.parse().map_err(serde::de::Error::custom))
            .transpose()
    }

    fn encode<S: serde::Serializer>(value: &Option<u32>, s: S) -> Result<S::Ok, S::Error> {
        value.map(|n| n.to_string()).serialize(s)
    }

    #[derive(Deserialize, Serialize, JsonSchema)]
    struct Counters {
        #[serde(serialize_with = "encode", deserialize_with = "decode")]
        #[schema(value_type = Option<String>)]
        required: Option<u32>,
        #[serde(default, serialize_with = "encode", deserialize_with = "decode")]
        #[schema(value_type = Option<String>)]
        defaulted: Option<u32>,
    }

    #[test]
    fn wire_nullability_and_serde_missing_field_behavior_are_independent() {
        let schema = serde_json::to_value(Counters::schema()).unwrap();
        assert_eq!(schema["required"], json!(["required"]));
        for key in ["required", "defaulted"] {
            assert_eq!(
                schema["properties"][key]["anyOf"],
                json!([{"type":"string"},{"type":"null"}])
            );
        }
        assert!(serde_json::from_value::<Counters>(json!({})).is_err());
        for required in [json!("42"), Value::Null] {
            let counters: Counters = serde_json::from_value(json!({"required":required})).unwrap();
            assert_eq!(
                serde_json::to_value(counters).unwrap(),
                json!({"required":required,"defaulted":null})
            );
        }
    }
}
