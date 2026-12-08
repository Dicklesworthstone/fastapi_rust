//! Real Serde wire formats and their derived schemas, independent of the HTTP runtime.

use fastapi_macros::JsonSchema;
use fastapi_openapi::JsonSchema as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[test]
fn aliases_describe_accepted_enum_names_and_only_canonical_output() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    enum State {
        #[serde(
            rename(serialize = "active", deserialize = "enabled"),
            alias = "on",
            alias = "yes"
        )]
        Active,
        Off,
    }

    for spelling in ["enabled", "on", "yes"] {
        let state: State = serde_json::from_value(json!(spelling)).unwrap();
        assert_eq!(serde_json::to_value(state).unwrap(), "active");
    }
    let input = serde_json::to_value(State::input_schema()).unwrap();
    let output = serde_json::to_value(State::output_schema()).unwrap();
    assert_eq!(input["enum"], json!(["enabled", "on", "yes", "Off"]));
    assert_eq!(output["enum"], json!(["active", "Off"]));
}

#[test]
fn payload_aliases_use_the_correct_key_or_discriminator_in_each_representation() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    enum External {
        #[serde(alias = "Legacy")]
        Current(u32),
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Internal {
        #[serde(alias = "Legacy")]
        Current { count: u32 },
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", content = "payload")]
    enum Adjacent {
        #[serde(alias = "Legacy")]
        Current(u32),
    }

    let external: External = serde_json::from_value(json!({"Legacy": 2})).unwrap();
    assert_eq!(
        serde_json::to_value(external).unwrap(),
        json!({"Current": 2})
    );
    let input = serde_json::to_value(External::input_schema()).unwrap();
    let output = serde_json::to_value(External::output_schema()).unwrap();
    assert_eq!(input["oneOf"][1]["required"], json!(["Legacy"]));
    assert_eq!(input["oneOf"][1]["properties"]["Legacy"]["type"], "integer");
    assert_eq!(output["oneOf"].as_array().unwrap().len(), 1);
    assert_eq!(output["oneOf"][0]["required"], json!(["Current"]));

    let internal: Internal = serde_json::from_value(json!({"kind":"Legacy", "count":2})).unwrap();
    assert_eq!(
        serde_json::to_value(internal).unwrap(),
        json!({"kind":"Current", "count":2})
    );
    let adjacent: Adjacent = serde_json::from_value(json!({"kind":"Legacy", "payload":2})).unwrap();
    assert_eq!(
        serde_json::to_value(adjacent).unwrap(),
        json!({"kind":"Current", "payload":2})
    );
    for (input, output, key) in [
        (Internal::input_schema(), Internal::output_schema(), "count"),
        (
            Adjacent::input_schema(),
            Adjacent::output_schema(),
            "payload",
        ),
    ] {
        let input = serde_json::to_value(input).unwrap();
        let output = serde_json::to_value(output).unwrap();
        assert_eq!(
            input["oneOf"][1]["properties"]["kind"]["enum"],
            json!(["Legacy"])
        );
        assert_eq!(input["oneOf"][1]["properties"][key]["type"], "integer");
        assert_eq!(output["oneOf"].as_array().unwrap().len(), 1);
        assert_eq!(
            output["oneOf"][0]["properties"]["kind"]["enum"],
            json!(["Current"])
        );
    }
}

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
fn recursive_flattening_without_an_object_boundary_remains_rejected() {
    // This model has no finite serialized value. In contrast, the closed
    // recursive newtype payload below has finite values and now has a schema.
    let error = std::panic::catch_unwind(RecursiveFlatten::schema)
        .expect_err("flattening must not recurse forever");
    let message = error
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| error.downcast_ref::<&str>().copied())
        .unwrap();
    assert!(message.contains("recursive flattened fields"), "{message}");
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct RecursiveFlatNode {
    id: u32,
    #[serde(flatten)]
    fields: RecursiveFlatFields,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct RecursiveFlatFields {
    next: Option<Box<RecursiveFlatNode>>,
}

#[test]
fn recursive_composition_flattened_models_match_serde_from_either_root() {
    let fields_body = json!({"next":{"id":7,"next":null}});
    let fields: RecursiveFlatFields = serde_json::from_value(fields_body.clone()).unwrap();
    assert_eq!(serde_json::to_value(fields).unwrap(), fields_body);
    let node_body = json!({"id":1,"next":{"id":2,"next":null}});
    let node: RecursiveFlatNode = serde_json::from_value(node_body.clone()).unwrap();
    assert_eq!(serde_json::to_value(node).unwrap(), node_body);
    for invalid in [
        json!({"next":{"id":"invalid","next":null}}),
        json!({"next":{"next":null}}),
    ] {
        assert!(serde_json::from_value::<RecursiveFlatFields>(invalid).is_err());
    }

    for mode in [
        fastapi_openapi::SchemaMode::Input,
        fastapi_openapi::SchemaMode::Output,
    ] {
        let fields = serde_json::to_value(fastapi_openapi::SchemaGenerator::json_schema_for::<
            RecursiveFlatFields,
        >(mode))
        .unwrap();
        let node = serde_json::to_value(fastapi_openapi::SchemaGenerator::json_schema_for::<
            RecursiveFlatNode,
        >(mode))
        .unwrap();
        assert_eq!(node["properties"]["id"]["type"], "integer");
        assert!(node["properties"].get("next").is_some());
        assert!(node["properties"].get("fields").is_none());
        assert_eq!(
            fields["properties"]["next"]["anyOf"][0]["properties"]["id"]["type"],
            "integer"
        );
        for document in [fields, node] {
            assert_local_references(&document, &document);
            let decoded: fastapi_openapi::Schema =
                serde_json::from_value(document.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), document);
        }
    }
}

#[test]
fn recursive_composition_tagged_payloads_match_serde_from_either_root() {
    let body = json!({"child":{"kind":"Branch","child":{"kind":"Leaf"}}});
    let decoded: ClosedBranch = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), body);
    for invalid in [
        json!({"unexpected":true}),
        json!({"child":{"kind":"Branch","child":null,"unexpected":true}}),
        json!({"child":{"kind":"unknown"}}),
        json!({"child":{"child":null}}),
    ] {
        assert!(serde_json::from_value::<ClosedBranch>(invalid).is_err());
    }

    for mode in [
        fastapi_openapi::SchemaMode::Input,
        fastapi_openapi::SchemaMode::Output,
    ] {
        let closed = serde_json::to_value(fastapi_openapi::SchemaGenerator::json_schema_for::<
            ClosedBranch,
        >(mode))
        .unwrap();
        let event = serde_json::to_value(fastapi_openapi::SchemaGenerator::json_schema_for::<
            RecursiveNewtype,
        >(mode))
        .unwrap();
        assert_eq!(closed["additionalProperties"], false);
        assert!(closed["properties"].get("kind").is_none());
        for branch in [
            &closed["properties"]["child"]["anyOf"][0]["oneOf"][0],
            &event["oneOf"][0],
        ] {
            assert_eq!(branch["additionalProperties"], false);
            assert_eq!(branch["properties"]["kind"]["enum"], json!(["Branch"]));
            assert!(branch["properties"].get("child").is_some());
        }
        for document in [closed, event] {
            assert_local_references(&document, &document);
            let decoded: fastapi_openapi::Schema =
                serde_json::from_value(document.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), document);
        }
    }
}

#[test]
fn recursive_composition_components_are_independent_of_registration_order() {
    fn document(mode: fastapi_openapi::SchemaMode, reverse: bool) -> Value {
        type Root = (
            &'static str,
            fn(&fastapi_openapi::SchemaGenerator) -> fastapi_openapi::Schema,
        );
        let generator = fastapi_openapi::SchemaGenerator::for_openapi_mode(mode);
        let mut roots: [Root; 4] = [
            (
                "flat_node",
                fastapi_openapi::SchemaGenerator::subschema::<RecursiveFlatNode>,
            ),
            (
                "flat_fields",
                fastapi_openapi::SchemaGenerator::subschema::<RecursiveFlatFields>,
            ),
            (
                "closed_branch",
                fastapi_openapi::SchemaGenerator::subschema::<ClosedBranch>,
            ),
            (
                "tagged_enum",
                fastapi_openapi::SchemaGenerator::subschema::<RecursiveNewtype>,
            ),
        ];
        if reverse {
            roots.reverse();
        }
        let roots = roots
            .into_iter()
            .map(|(name, generate)| (name, generate(&generator)))
            .collect::<std::collections::HashMap<_, _>>();
        json!({"roots":roots,"components":{"schemas":generator.into_schemas()}})
    }

    for mode in [
        fastapi_openapi::SchemaMode::Input,
        fastapi_openapi::SchemaMode::Output,
    ] {
        let forward = document(mode, false);
        assert_eq!(forward, document(mode, true));
        assert_local_references(&forward, &forward);
    }
}

#[test]
fn recursive_composition_preserves_directional_generic_payload_contracts() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Event<T> {
        #[serde(rename(serialize = "branchOut", deserialize = "branch_in"))]
        Branch(Payload<T>),
        Leaf,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Payload<T> {
        #[serde(rename(serialize = "valueOut", deserialize = "value_in"))]
        value: T,
        #[serde(skip_serializing_if = "Option::is_none")]
        child: Option<Box<Event<T>>>,
        #[serde(skip_serializing)]
        secret: Option<String>,
    }

    let body = json!({
        "value_in":1,"secret":"top",
        "child":{"kind":"branch_in","value_in":2,"secret":"nested"}
    });
    let value: Payload<u32> = serde_json::from_value(body).unwrap();
    assert_eq!(value.secret.as_deref(), Some("top"));
    assert!(matches!(
        value.child.as_deref(),
        Some(Event::Branch(child)) if child.secret.as_deref() == Some("nested")
    ));
    assert_eq!(
        serde_json::to_value(value).unwrap(),
        json!({"valueOut":1,"child":{"kind":"branchOut","valueOut":2}})
    );
    assert!(serde_json::from_value::<Payload<u32>>(json!({"valueOut":1})).is_err());
    assert!(
        serde_json::from_value::<Payload<u32>>(json!({
            "value_in":1,"child":{"kind":"branch_in","value_in":"invalid"}
        }))
        .is_err()
    );

    let mut direction_keys = Vec::new();
    for (mode, field, absent, tag) in [
        (
            fastapi_openapi::SchemaMode::Input,
            "value_in",
            "valueOut",
            "branch_in",
        ),
        (
            fastapi_openapi::SchemaMode::Output,
            "valueOut",
            "value_in",
            "branchOut",
        ),
    ] {
        let generator = fastapi_openapi::SchemaGenerator::for_openapi_mode(mode);
        let numbers = serde_json::to_value(generator.subschema::<Payload<u32>>()).unwrap();
        let strings = serde_json::to_value(generator.subschema::<Payload<String>>()).unwrap();
        for (root, kind) in [(&numbers, "integer"), (&strings, "string")] {
            assert_eq!(root["properties"][field]["type"], kind);
            assert!(root["properties"].get(absent).is_none());
            assert_eq!(root["additionalProperties"], false);
            let nested = &root["properties"]["child"]["anyOf"][0]["oneOf"][0];
            assert_eq!(nested["properties"][field]["type"], kind);
            assert_eq!(nested["properties"]["kind"]["enum"], json!([tag]));
            assert_eq!(nested["additionalProperties"], false);
            assert_eq!(
                root["properties"].get("secret").is_some(),
                mode == fastapi_openapi::SchemaMode::Input
            );
        }
        let definitions = generator.into_schemas();
        direction_keys.push(
            definitions
                .keys()
                .cloned()
                .collect::<std::collections::HashSet<_>>(),
        );
        let document = json!({
            "numbers":numbers,"strings":strings,
            "components":{"schemas":definitions}
        });
        assert_local_references(&document, &document);
    }
    assert!(direction_keys[0].is_disjoint(&direction_keys[1]));
}

#[test]
fn recursive_composition_failures_preserve_shared_generator_state() {
    for mode in [
        fastapi_openapi::SchemaMode::Input,
        fastapi_openapi::SchemaMode::Output,
    ] {
        let generator = fastapi_openapi::SchemaGenerator::for_openapi_mode(mode);
        let closed = generator.subschema::<ClosedBranch>();
        for _ in 0..2 {
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    generator.subschema::<RecursiveFlatten>()
                }))
                .is_err()
            );
        }
        let flattened = generator.subschema::<RecursiveFlatFields>();
        let definitions = generator.into_schemas();
        assert!(
            definitions
                .keys()
                .all(|name| !name.contains("RecursiveFlatten"))
        );
        let document = json!({
            "closed":closed,"flattened":flattened,
            "components":{"schemas":definitions}
        });
        assert_local_references(&document, &document);
    }
}

#[test]
fn recursive_composition_keeps_flattened_name_and_closed_object_rejections() {
    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct DuplicateNode {
        id: u32,
        #[serde(flatten)]
        fields: DuplicateFields,
    }

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct DuplicateFields {
        id: u32,
        next: Option<Box<DuplicateNode>>,
    }

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct ClosedNode {
        id: u32,
        #[serde(flatten)]
        fields: ClosedFields,
    }

    #[derive(JsonSchema)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct ClosedFields {
        next: Option<Box<ClosedNode>>,
    }

    for (build, diagnostic) in [
        (
            DuplicateFields::schema as fn() -> fastapi_openapi::Schema,
            "duplicate flattened property id",
        ),
        (
            ClosedFields::schema,
            "Serde flatten cannot be combined with deny_unknown_fields",
        ),
    ] {
        let error = std::panic::catch_unwind(build).expect_err("ambiguous flattened contract");
        let message = error
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| error.downcast_ref::<&str>().copied())
            .unwrap();
        assert!(message.contains(diagnostic), "{message}");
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

    #[derive(Clone, Serialize, Deserialize, JsonSchema)]
    #[serde(from = "Vec<String>", into = "String")]
    struct Label(String);

    impl From<Vec<String>> for Label {
        fn from(words: Vec<String>) -> Self {
            Self(words.join(" "))
        }
    }

    impl From<Label> for String {
        fn from(label: Label) -> Self {
            label.0
        }
    }

    #[test]
    fn whole_model_deserializes_an_array_and_serializes_a_string() {
        let label: Label = serde_json::from_value(json!(["main", "street"])).unwrap();
        assert_eq!(serde_json::to_value(label).unwrap(), json!("main street"));
        assert!(serde_json::from_value::<Label>(json!("main street")).is_err());
        assert_eq!(
            serde_json::to_value(Label::input_schema()).unwrap(),
            json!({"type":"array", "items":{"type":"string"}})
        );
        assert_eq!(
            serde_json::to_value(Label::output_schema()).unwrap(),
            json!({"type":"string"})
        );
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(from = "u32")]
    struct Count {
        total: u32,
    }

    impl From<u32> for Count {
        fn from(total: u32) -> Self {
            Self { total }
        }
    }

    #[test]
    fn input_conversion_preserves_struct_inference_for_output() {
        let count: Count = serde_json::from_value(json!(7)).unwrap();
        assert_eq!(serde_json::to_value(count).unwrap(), json!({"total":7}));
        let input = serde_json::to_value(Count::input_schema()).unwrap();
        let output = serde_json::to_value(Count::output_schema()).unwrap();
        assert_eq!(input["type"], "integer");
        assert_eq!(output["properties"]["total"]["type"], "integer");
        assert_eq!(output["required"], json!(["total"]));
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(try_from = "Vec<TreeCode>")]
    enum TreeCode {
        Branch(Vec<Self>),
    }

    impl TryFrom<Vec<TreeCode>> for TreeCode {
        type Error = &'static str;

        fn try_from(nodes: Vec<Self>) -> Result<Self, Self::Error> {
            if nodes.len() > 1 {
                return Err("at most one child");
            }
            Ok(Self::Branch(nodes))
        }
    }

    #[test]
    fn recursive_fallible_conversion_keeps_the_input_graph_and_the_enum_output() {
        let value: TreeCode = serde_json::from_value(json!([[]])).unwrap();
        assert!(serde_json::from_value::<TreeCode>(json!([[], []])).is_err());
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!({"Branch":[{"Branch":[]}]})
        );

        let schema = serde_json::to_value(TreeCode::input_schema()).unwrap();
        let child = schema["items"]["$ref"]
            .as_str()
            .unwrap()
            .strip_prefix('#')
            .unwrap();
        assert_eq!(schema.pointer(child).unwrap()["type"], "array");
        assert_local_references(&schema, &schema);
        let output = serde_json::to_value(TreeCode::output_schema()).unwrap();
        assert_eq!(output["oneOf"][0]["properties"]["Branch"]["type"], "array");
        assert_local_references(&output, &output);
    }

    trait Family {
        type Value;
        const NAME: &'static str;
        const CODE: u32;
    }

    // The domain marker deliberately has neither Serde nor JsonSchema impls.
    struct PrivateFamily;

    impl Family for PrivateFamily {
        type Value = String;
        const NAME: &'static str = "private";
        const CODE: u32 = 7;
    }

    mod family_codec {
        use super::Family;
        use serde::{Deserialize, Deserializer, Serializer, de::Error};
        use std::marker::PhantomData;

        pub(super) fn deserialize<'de, T: Family, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<PhantomData<T>, D::Error> {
            if String::deserialize(deserializer)? == T::NAME {
                Ok(PhantomData)
            } else {
                Err(D::Error::custom("unknown family"))
            }
        }

        pub(super) fn serialize<T: Family, S: Serializer>(
            _: &PhantomData<T>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            serializer.serialize_u32(T::CODE)
        }
    }

    #[derive(Deserialize, Serialize, JsonSchema)]
    #[serde(bound = "")]
    #[schema(bound = "")]
    struct FamilyToken<T>
    where
        T: Family,
    {
        #[serde(with = "family_codec")]
        #[schema(input_type = String, output_type = u32)]
        family: std::marker::PhantomData<T>,
    }

    #[derive(JsonSchema)]
    #[schema(bound = "F::Value: fastapi_openapi::JsonSchema")]
    struct TreeByFamily<F>
    where
        F: Family,
    {
        value: F::Value,
        children: Vec<Self>,
    }

    #[test]
    fn opaque_generic_markers_need_only_their_declared_wire_schema_bounds() {
        let value: FamilyToken<PrivateFamily> =
            serde_json::from_value(json!({"family":"private"})).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!({"family":7}));
        for (schema, expected) in [
            (FamilyToken::<PrivateFamily>::input_schema(), "string"),
            (FamilyToken::<PrivateFamily>::output_schema(), "integer"),
        ] {
            let schema = serde_json::to_value(schema).unwrap();
            assert_eq!(schema["properties"]["family"]["type"], expected);
        }
    }

    #[test]
    fn explicit_associated_type_predicates_preserve_recursive_schema_resolution() {
        let tree = TreeByFamily::<PrivateFamily> {
            value: String::from("root"),
            children: vec![],
        };
        assert_eq!(tree.value, "root");
        assert!(tree.children.is_empty());
        let schema = serde_json::to_value(TreeByFamily::<PrivateFamily>::schema()).unwrap();
        assert_eq!(schema["properties"]["value"]["type"], "string");
        assert!(schema["properties"]["children"]["items"]["$ref"].is_string());
        assert_local_references(&schema, &schema);
    }

    fn decode<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
        Option::<String>::deserialize(d)?
            .map(|s| s.parse().map_err(serde::de::Error::custom))
            .transpose()
    }

    fn encode<S: serde::Serializer>(value: &Option<u32>, s: S) -> Result<S::Ok, S::Error> {
        value.map(|n| n.to_string()).serialize(s)
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", content = "value")]
    enum Encoded {
        Read(
            #[serde(deserialize_with = "decode")]
            #[schema(input_type = Option<String>)]
            Option<u32>,
        ),
        Write {
            #[serde(serialize_with = "encode")]
            #[schema(output_type = Option<String>)]
            count: Option<u32>,
        },
    }

    #[test]
    fn one_sided_enum_field_codecs_infer_the_unmodified_side() {
        let read: Encoded = serde_json::from_value(json!({"kind":"Read","value":"8"})).unwrap();
        let write: Encoded =
            serde_json::from_value(json!({"kind":"Write","value":{"count":9}})).unwrap();
        assert_eq!(
            serde_json::to_value(read).unwrap(),
            json!({"kind":"Read","value":8})
        );
        assert_eq!(
            serde_json::to_value(write).unwrap(),
            json!({"kind":"Write","value":{"count":"9"}})
        );
        for (schema, read_type, write_type) in [
            (Encoded::input_schema(), "string", "integer"),
            (Encoded::output_schema(), "integer", "string"),
        ] {
            let schema = serde_json::to_value(schema).unwrap();
            let read = &schema["oneOf"][0]["properties"]["value"];
            let write = &schema["oneOf"][1]["properties"]["value"]["properties"]["count"];
            assert_eq!(read["anyOf"][0]["type"], read_type);
            assert_eq!(write["anyOf"][0]["type"], write_type);
            assert_eq!(read["anyOf"][1]["type"], "null");
            assert_eq!(write["anyOf"][1]["type"], "null");
        }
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
        let output = serde_json::to_value(fastapi_openapi::SchemaGenerator::json_schema_for::<
            Counters,
        >(fastapi_openapi::SchemaMode::Output))
        .unwrap();
        assert_eq!(output["required"], json!(["required", "defaulted"]));
        assert_eq!(output["properties"], schema["properties"]);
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

mod directional {
    use super::*;
    use fastapi_openapi::{SchemaGenerator, SchemaMode};

    fn schema<T: fastapi_openapi::JsonSchema>(mode: SchemaMode) -> Value {
        serde_json::to_value(SchemaGenerator::json_schema_for::<T>(mode)).unwrap()
    }

    fn required(schema: &Value) -> Vec<&str> {
        schema
            .get("required")
            .and_then(Value::as_array)
            .map(|names| names.iter().map(|name| name.as_str().unwrap()).collect())
            .unwrap_or_default()
    }

    fn external_payload<'a>(schema: &'a Value, name: &str) -> &'a Value {
        schema["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|branch| branch.get("properties")?.get(name))
            .expect("documented external variant")
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(
        deny_unknown_fields,
        rename_all(serialize = "camelCase", deserialize = "snake_case")
    )]
    struct Account {
        #[serde(skip_serializing)]
        password: String,
        #[serde(skip_deserializing)]
        server_id: u64,
        #[serde(rename(serialize = "displayName", deserialize = "user_name"))]
        name: String,
        #[serde(default)]
        retry_count: u32,
        note: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        nickname: Option<String>,
    }

    #[test]
    fn named_models_separate_input_credentials_from_output_fields_and_presence() {
        let input = schema::<Account>(SchemaMode::Input);
        let output = schema::<Account>(SchemaMode::Output);
        assert_eq!(input, serde_json::to_value(Account::schema()).unwrap());
        assert_eq!(required(&input), ["password", "user_name"]);
        assert_eq!(
            required(&output),
            ["serverId", "displayName", "retryCount", "note"]
        );
        assert!(input["properties"].get("server_id").is_none());
        assert!(input["properties"].get("serverId").is_none());
        assert!(output["properties"].get("password").is_none());
        assert!(output["properties"].get("user_name").is_none());
        assert_eq!(
            output["properties"]["note"]["anyOf"],
            json!([{"type":"string"},{"type":"null"}])
        );
        assert!(output["properties"].get("nickname").is_some());

        let account: Account =
            serde_json::from_value(json!({"password":"secret","user_name":"Ada"})).unwrap();
        assert_eq!(account.password, "secret");
        assert_eq!(account.server_id, 0);
        assert_eq!(
            serde_json::to_value(&account).unwrap(),
            json!({"serverId":0,"displayName":"Ada","retryCount":0,"note":null})
        );
        assert!(serde_json::from_value::<Account>(json!({"user_name":"Ada"})).is_err());
        assert!(
            serde_json::from_value::<Account>(json!({"password":"secret","displayName":"Ada"}))
                .is_err()
        );
        let populated = Account {
            nickname: Some("A".to_string()),
            note: Some("visible".to_string()),
            ..account
        };
        assert_eq!(
            serde_json::to_value(populated).unwrap(),
            json!({"serverId":0,"displayName":"Ada","retryCount":0,"note":"visible","nickname":"A"})
        );
    }

    #[derive(Default, Serialize, Deserialize, JsonSchema)]
    #[serde(
        default,
        rename_all(serialize = "SCREAMING_SNAKE_CASE", deserialize = "kebab-case")
    )]
    struct Defaulted {
        retry_count: u32,
        optional: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        labels: Vec<String>,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all(serialize = "camelCase"))]
    struct OneSided {
        #[serde(rename(deserialize = "request"))]
        field_name: u32,
    }

    #[test]
    fn container_defaults_and_one_sided_renames_keep_their_direction() {
        let input = schema::<Defaulted>(SchemaMode::Input);
        let output = schema::<Defaulted>(SchemaMode::Output);
        assert!(required(&input).is_empty());
        assert_eq!(required(&output), ["RETRY_COUNT", "OPTIONAL"]);
        assert!(input["properties"].get("retry-count").is_some());
        assert!(output["properties"].get("RETRY_COUNT").is_some());
        let defaulted: Defaulted = serde_json::from_value(json!({})).unwrap();
        assert_eq!(
            serde_json::to_value(defaulted).unwrap(),
            json!({"RETRY_COUNT":0,"OPTIONAL":null})
        );

        let input = schema::<OneSided>(SchemaMode::Input);
        let output = schema::<OneSided>(SchemaMode::Output);
        assert_eq!(required(&input), ["request"]);
        assert_eq!(required(&output), ["fieldName"]);
        let value: OneSided = serde_json::from_value(json!({"request":7})).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!({"fieldName":7}));
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(
        rename_all(serialize = "snake_case", deserialize = "SCREAMING_SNAKE_CASE"),
        rename_all_fields(serialize = "camelCase", deserialize = "snake_case")
    )]
    enum Event {
        #[serde(skip_serializing)]
        Credentials {
            password_hash: String,
        },
        #[serde(skip_deserializing)]
        Receipt {
            server_id: u32,
        },
        #[serde(
            rename(serialize = "dataOut", deserialize = "data_in"),
            rename_all(serialize = "kebab-case", deserialize = "SCREAMING_SNAKE_CASE")
        )]
        Record {
            item_count: u32,
            #[serde(rename(serialize = "outputNote", deserialize = "input_note"), default)]
            note: String,
            #[serde(skip_serializing)]
            internal_secret: Option<String>,
            #[serde(skip_deserializing)]
            server_clock: u64,
            #[serde(skip_serializing_if = "Option::is_none")]
            label: Option<String>,
        },
        IdleState,
    }

    #[test]
    fn external_enums_apply_directional_variant_field_and_container_rules() {
        let input = schema::<Event>(SchemaMode::Input);
        let output = schema::<Event>(SchemaMode::Output);
        let request_record = external_payload(&input, "data_in");
        let response_record = external_payload(&output, "dataOut");
        assert_eq!(required(request_record), ["ITEM_COUNT"]);
        assert_eq!(
            required(response_record),
            ["item-count", "outputNote", "server-clock"]
        );
        assert!(
            request_record["properties"]
                .get("INTERNAL_SECRET")
                .is_some()
        );
        assert!(request_record["properties"].get("SERVER_CLOCK").is_none());
        assert!(
            response_record["properties"]
                .get("internal-secret")
                .is_none()
        );
        assert_eq!(
            external_payload(&input, "CREDENTIALS")["properties"]["password_hash"]["type"],
            "string"
        );
        assert_eq!(
            external_payload(&output, "receipt")["properties"]["serverId"]["type"],
            "integer"
        );
        assert!(
            input["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .all(|branch| branch["properties"].get("RECEIPT").is_none())
        );
        assert!(
            output["oneOf"]
                .as_array()
                .unwrap()
                .iter()
                .all(|branch| branch["properties"].get("credentials").is_none())
        );

        let event: Event = serde_json::from_value(json!({"data_in":{"ITEM_COUNT":3}})).unwrap();
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            json!({"dataOut":{"item-count":3,"outputNote":"","server-clock":0}})
        );
        let idle: Event = serde_json::from_value(json!("IDLE_STATE")).unwrap();
        assert_eq!(serde_json::to_value(idle).unwrap(), json!("idle_state"));
        assert!(serde_json::from_value::<Event>(json!({"RECEIPT":{"server_id":9}})).is_err());
        assert!(
            serde_json::to_value(Event::Credentials {
                password_hash: "private".into()
            })
            .is_err()
        );
        assert_eq!(
            serde_json::to_value(Event::Receipt { server_id: 9 }).unwrap(),
            json!({"receipt":{"serverId":9}})
        );
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(
        tag = "kind",
        content = "payload",
        rename_all(serialize = "snake_case", deserialize = "SCREAMING_SNAKE_CASE")
    )]
    enum Adjacent {
        DataField {
            #[serde(skip_serializing)]
            write_only: String,
            #[serde(skip_deserializing)]
            read_only: u32,
            #[serde(default)]
            count: u32,
        },
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(untagged, deny_unknown_fields)]
    enum Untagged {
        Record {
            #[serde(rename(serialize = "response", deserialize = "request"))]
            value: u32,
        },
        Unit,
    }

    #[test]
    fn adjacent_and_untagged_payloads_retain_direction_and_actual_wire_shapes() {
        let input = schema::<Adjacent>(SchemaMode::Input);
        let output = schema::<Adjacent>(SchemaMode::Output);
        let request_branch = &input["oneOf"][0];
        let response_branch = &output["oneOf"][0];
        assert_eq!(
            request_branch["properties"]["kind"]["enum"],
            json!(["DATA_FIELD"])
        );
        assert_eq!(
            response_branch["properties"]["kind"]["enum"],
            json!(["data_field"])
        );
        assert_eq!(
            required(&request_branch["properties"]["payload"]),
            ["write_only"]
        );
        assert_eq!(
            required(&response_branch["properties"]["payload"]),
            ["read_only", "count"]
        );
        let value: Adjacent =
            serde_json::from_value(json!({"kind":"DATA_FIELD","payload":{"write_only":"secret"}}))
                .unwrap();
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!({"kind":"data_field","payload":{"read_only":0,"count":0}})
        );

        let input = schema::<Untagged>(SchemaMode::Input);
        let output = schema::<Untagged>(SchemaMode::Output);
        assert_eq!(required(&input["anyOf"][0]), ["request"]);
        assert_eq!(required(&output["anyOf"][0]), ["response"]);
        let value: Untagged = serde_json::from_value(json!({"request":4})).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!({"response":4}));
        assert!(serde_json::from_value::<Untagged>(json!({"response":4})).is_err());
    }

    #[derive(Default, Serialize, Deserialize, JsonSchema)]
    #[serde(default)]
    struct FlatFields {
        #[serde(rename(serialize = "countOut", deserialize = "count_in"))]
        count: u32,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Flat {
        label: String,
        #[serde(flatten)]
        fields: FlatFields,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(transparent)]
    struct Transparent(FlatFields);

    #[test]
    fn flattened_models_and_transparent_wrappers_share_the_selected_mode() {
        let input = schema::<Flat>(SchemaMode::Input);
        let output = schema::<Flat>(SchemaMode::Output);
        assert_eq!(required(&input), ["label"]);
        assert_eq!(required(&output), ["label", "countOut"]);
        assert!(input["properties"].get("count_in").is_some());
        assert!(output["properties"].get("countOut").is_some());
        let value: Flat = serde_json::from_value(json!({"label":"flat"})).unwrap();
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!({"label":"flat","countOut":0})
        );
        let input = schema::<Transparent>(SchemaMode::Input);
        let output = schema::<Transparent>(SchemaMode::Output);
        assert!(required(&input).is_empty());
        assert_eq!(required(&output), ["countOut"]);
        let value: Transparent = serde_json::from_value(json!({"count_in":6})).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!({"countOut":6}));
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    enum TupleDirections {
        Input(#[serde(skip_serializing)] u32),
        Output(#[serde(skip_deserializing)] u32),
        Pair(
            #[serde(skip_serializing)] u32,
            #[serde(skip_deserializing)] String,
            bool,
        ),
    }

    #[test]
    fn fixed_tuple_and_newtype_variant_skips_change_each_wire_shape() {
        let input = schema::<TupleDirections>(SchemaMode::Input);
        let output = schema::<TupleDirections>(SchemaMode::Output);
        assert_eq!(external_payload(&input, "Input")["type"], "integer");
        assert_eq!(external_payload(&output, "Output")["type"], "integer");
        let input_pair = external_payload(&input, "Pair");
        let output_pair = external_payload(&output, "Pair");
        assert_eq!(input_pair["prefixItems"][0]["type"], "integer");
        assert_eq!(output_pair["prefixItems"][0]["type"], "string");
        assert_eq!(input_pair["prefixItems"][1]["type"], "boolean");
        assert_eq!(output_pair["prefixItems"][1]["type"], "boolean");
        assert_eq!(input_pair["minItems"], 2);
        assert_eq!(output_pair["maxItems"], 2);

        let value: TupleDirections = serde_json::from_value(json!({"Input":7})).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!("Input"));
        let value: TupleDirections = serde_json::from_value(json!("Output")).unwrap();
        assert_eq!(serde_json::to_value(value).unwrap(), json!({"Output":0}));
        let value: TupleDirections = serde_json::from_value(json!({"Pair":[7,true]})).unwrap();
        assert_eq!(
            serde_json::to_value(value).unwrap(),
            json!({"Pair":["",true]})
        );
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum RecursiveEvent {
        #[serde(rename(serialize = "nodeOut", deserialize = "node_in"))]
        Node {
            #[serde(rename(serialize = "valueOut", deserialize = "value_in"))]
            value: u32,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            next: Option<Box<RecursiveEvent>>,
            #[serde(skip_serializing)]
            secret: Option<String>,
        },
    }

    #[test]
    fn recursive_internal_enums_keep_direction_in_every_resolving_definition() {
        let input = schema::<RecursiveEvent>(SchemaMode::Input);
        let output = schema::<RecursiveEvent>(SchemaMode::Output);
        for (document, tag, field, absent) in [
            (&input, "node_in", "value_in", "valueOut"),
            (&output, "nodeOut", "valueOut", "value_in"),
        ] {
            assert_local_references(document, document);
            for definition in document["$defs"].as_object().unwrap().values() {
                let branch = &definition["oneOf"][0];
                assert_eq!(branch["properties"]["kind"]["enum"], json!([tag]));
                assert!(branch["properties"].get(field).is_some());
                assert!(branch["properties"].get(absent).is_none());
            }
        }
        let request_ref = &input["oneOf"][0]["properties"]["next"]["anyOf"][0]["$ref"];
        let response_ref = &output["oneOf"][0]["properties"]["next"]["anyOf"][0]["$ref"];
        assert!(request_ref.is_string());
        assert!(response_ref.is_string());
        assert_ne!(request_ref, response_ref);
        let event: RecursiveEvent = serde_json::from_value(json!({
            "kind":"node_in","value_in":1,"secret":"private",
            "next":{"kind":"node_in","value_in":2}
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            json!({"kind":"nodeOut","valueOut":1,"next":{"kind":"nodeOut","valueOut":2}})
        );
    }
}

#[test]
fn unknown_internal_tags_preserve_known_payload_validation_and_canonical_output() {
    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", deny_unknown_fields)]
    enum Event {
        #[serde(rename(deserialize = "created", serialize = "creation"), alias = "old")]
        Created { id: u32 },
        #[serde(skip_deserializing)]
        Local,
        #[serde(other, rename = "unknown")]
        Other,
    }

    for kind in ["next_version", "Local", "unknown"] {
        let event: Event = serde_json::from_value(json!({"kind": kind, "extension": 42})).unwrap();
        assert_eq!(event, Event::Other);
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            json!({"kind": "unknown"})
        );
    }
    for known in ["created", "old"] {
        assert!(serde_json::from_value::<Event>(json!({"kind": known})).is_err());
        let event = serde_json::from_value::<Event>(json!({"kind": known, "id": 7})).unwrap();
        assert_eq!(event, Event::Created { id: 7 });
    }
    let input = serde_json::to_value(Event::input_schema()).unwrap();
    let branches = input["oneOf"].as_array().unwrap();
    assert_eq!(branches.len(), 3);
    assert_eq!(branches[0]["required"], json!(["id", "kind"]));
    let fallback = &branches[2];
    assert_eq!(fallback["required"], json!(["kind"]));
    assert!(fallback.get("additionalProperties").is_none());
    // A known name matches both string and enum, so fails this exclusive union.
    assert_eq!(
        fallback["properties"]["kind"]["oneOf"],
        json!([{"type":"string"},{"type":"string","enum":["created","old"]}])
    );
    let output = serde_json::to_value(Event::output_schema()).unwrap();
    let branches = output["oneOf"].as_array().unwrap();
    assert_eq!(branches.len(), 3);
    for (branch, tag) in branches.iter().zip(["creation", "Local", "unknown"]) {
        assert_eq!(branch["properties"]["kind"]["enum"], json!([tag]));
    }
    assert_eq!(
        serde_json::to_value(Event::Local).unwrap(),
        json!({"kind":"Local"})
    );
}

#[test]
fn adjacent_catchall_describes_optional_null_content_and_closed_envelope() {
    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "type", content = "data", deny_unknown_fields)]
    enum Message {
        Empty,
        #[serde(other)]
        Unknown,
    }

    for tag in ["Empty", "Unknown", "future"] {
        let expected = if tag == "Empty" {
            Message::Empty
        } else {
            Message::Unknown
        };
        for wire in [
            json!({"type":tag}),
            json!({"type":tag,"data":null}),
            json!({"data":null,"type":tag}),
        ] {
            assert_eq!(serde_json::from_value::<Message>(wire).unwrap(), expected);
        }
        for wire in [json!({"type":tag,"data":5}), json!({"type":tag,"extra":1})] {
            assert!(serde_json::from_value::<Message>(wire).is_err());
        }
    }
    let input = serde_json::to_value(Message::input_schema()).unwrap();
    let output = serde_json::to_value(Message::output_schema()).unwrap();
    assert_eq!(
        input["oneOf"][1]["properties"]["type"]["oneOf"][1]["enum"],
        json!(["Empty"])
    );
    for i in 0..2 {
        assert_eq!(
            input["oneOf"][i]["properties"]["data"],
            json!({"type":"null"})
        );
        assert_eq!(input["oneOf"][i]["required"], json!(["type"]));
        assert_eq!(input["oneOf"][i]["additionalProperties"], false);
        assert!(output["oneOf"][i]["properties"].get("data").is_none());
    }
    assert_eq!(
        serde_json::to_value(Message::Unknown).unwrap(),
        json!({"type":"Unknown"})
    );
}

#[test]
fn flattened_variant_fields_follow_recursive_input_and_output_contracts() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Metadata {
        #[serde(rename(deserialize = "label_in", serialize = "label_out"))]
        label: String,
        child: Option<Box<Event>>,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Event {
        Record {
            count: u32,
            #[serde(flatten)]
            metadata: Metadata,
        },
        End,
    }

    let event: Event = serde_json::from_value(json!({
        "kind":"Record", "count":1, "label_in":"root", "child":{"kind":"End"}
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(event).unwrap(),
        json!({"kind":"Record", "count":1, "label_out":"root", "child":{"kind":"End"}})
    );
    assert!(serde_json::from_value::<Event>(json!({"kind":"Record","count":1})).is_err());
    for (root, name, required) in [
        (
            Event::input_schema(),
            "label_in",
            json!(["count", "label_in", "kind"]),
        ),
        (
            Event::output_schema(),
            "label_out",
            json!(["count", "label_out", "child", "kind"]),
        ),
    ] {
        let root = serde_json::to_value(root).unwrap();
        let branch = &root["oneOf"][0];
        assert_eq!(branch["required"], required);
        assert_eq!(branch["properties"][name]["type"], "string");
        assert_eq!(branch["properties"]["kind"]["enum"], json!(["Record"]));
        assert!(branch["properties"].get("metadata").is_none());
        assert_local_references(&root, &root);
    }
}

#[test]
fn flattened_variant_map_values_keep_their_types_in_each_envelope() {
    macro_rules! model {
        ($name:ident $(, $attrs:meta)?) => {
            #[derive(Serialize, Deserialize, JsonSchema)]
            $(#[$attrs])?
            enum $name<T> {
                Record {
                    label: String,
                    #[serde(flatten)]
                    counts: T,
                },
            }
        };
    }
    model!(External);
    model!(Adjacent, serde(tag = "kind", content = "body"));
    model!(Untagged, serde(untagged));

    type Counts = std::collections::BTreeMap<String, u32>;
    let payload = json!({"label":"ok","extra":7});
    let external = json!({"Record":payload});
    let adjacent = json!({"kind":"Record","body":payload});
    let a: External<Counts> = serde_json::from_value(external.clone()).unwrap();
    let b: Adjacent<Counts> = serde_json::from_value(adjacent.clone()).unwrap();
    let c: Untagged<Counts> = serde_json::from_value(payload.clone()).unwrap();
    assert_eq!(serde_json::to_value(a).unwrap(), external);
    assert_eq!(serde_json::to_value(b).unwrap(), adjacent);
    assert_eq!(serde_json::to_value(c).unwrap(), payload);
    let invalid = json!({"label":"ok","extra":"bad"});
    assert!(serde_json::from_value::<Untagged<Counts>>(invalid).is_err());
    for (schema, pointer) in [
        (
            External::<Counts>::input_schema(),
            "/oneOf/0/properties/Record",
        ),
        (
            Adjacent::<Counts>::input_schema(),
            "/oneOf/0/properties/body",
        ),
        (Untagged::<Counts>::input_schema(), "/anyOf/0"),
    ] {
        let schema = serde_json::to_value(schema).unwrap();
        let branch = schema.pointer(pointer).unwrap();
        assert_eq!(branch["required"], json!(["label"]));
        assert_eq!(branch["properties"]["label"]["type"], "string");
        assert_eq!(branch["additionalProperties"]["type"], "integer");
    }
}

#[test]
#[should_panic(expected = "flattened fields must have object or map schemas")]
fn scalar_flattened_variant_payload_is_rejected_after_type_resolution() {
    #[allow(dead_code)]
    #[derive(JsonSchema)]
    enum Invalid {
        Record {
            #[serde(flatten)]
            field: String,
        },
    }
    let _ = Invalid::schema();
}

#[test]
#[should_panic(expected = "payload field conflicts with the internal Serde tag kind")]
fn flattened_field_cannot_silently_replace_the_variant_tag() {
    #[allow(dead_code)]
    #[derive(JsonSchema)]
    struct Metadata {
        kind: u32,
    }
    #[allow(dead_code)]
    #[derive(JsonSchema)]
    #[serde(tag = "kind")]
    enum Invalid {
        Record {
            #[serde(flatten)]
            fields: Metadata,
        },
    }
    let _ = Invalid::schema();
}

#[test]
fn defaulted_tuple_suffixes_match_actual_serde_input_and_output() {
    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    struct Versioned(
        Option<String>,
        #[serde(default = "initial_revision")] u32,
        #[serde(default)] Vec<String>,
    );

    fn initial_revision() -> u32 {
        7
    }

    let first: Versioned = serde_json::from_str("[null]").unwrap();
    assert_eq!(first, Versioned(None, 7, vec![]));
    assert_eq!(serde_json::to_value(first).unwrap(), json!([null, 7, []]));
    let second: Versioned = serde_json::from_value(json!(["a", 2])).unwrap();
    assert_eq!(serde_json::to_value(second).unwrap(), json!(["a", 2, []]));
    for invalid in [json!([]), json!(["a", null]), json!(["a", 2, [], 3])] {
        assert!(serde_json::from_value::<Versioned>(invalid).is_err());
    }

    for (schema, required) in [
        (Versioned::input_schema(), 1),
        (Versioned::output_schema(), 3),
    ] {
        let schema = serde_json::to_value(schema).unwrap();
        assert_eq!(schema["minItems"], required);
        assert_eq!(schema["maxItems"], 3);
        assert_eq!(schema["prefixItems"][0]["anyOf"][1]["type"], "null");
        assert_eq!(schema["prefixItems"][1]["type"], "integer");
        assert_eq!(schema["prefixItems"][2]["type"], "array");
        let recovered: fastapi_openapi::Schema = serde_json::from_value(schema.clone()).unwrap();
        assert_eq!(serde_json::to_value(recovered).unwrap(), schema);
    }
}

#[test]
fn positional_defaults_count_only_deserialized_fields() {
    #[derive(Default, Serialize, Deserialize, JsonSchema)]
    #[serde(default)]
    struct Snapshot(String, u32);

    #[derive(Serialize, Deserialize, JsonSchema)]
    enum Change {
        Record(
            String,
            #[serde(skip_deserializing)] bool,
            #[serde(default)] u32,
        ),
    }

    let snapshot: Snapshot = serde_json::from_value(json!([])).unwrap();
    assert_eq!(serde_json::to_value(snapshot).unwrap(), json!(["", 0]));
    let input = serde_json::to_value(Snapshot::input_schema()).unwrap();
    let output = serde_json::to_value(Snapshot::output_schema()).unwrap();
    assert_eq!(input["minItems"], 0);
    assert_eq!(output["minItems"], 2);

    let change: Change = serde_json::from_value(json!({"Record":["x"]})).unwrap();
    assert_eq!(
        serde_json::to_value(change).unwrap(),
        json!({"Record":["x",false,0]})
    );
    assert!(serde_json::from_value::<Change>(json!({"Record":["x",false]})).is_err());
    let input = serde_json::to_value(Change::input_schema()).unwrap();
    let output = serde_json::to_value(Change::output_schema()).unwrap();
    let input = &input["oneOf"][0]["properties"]["Record"];
    let output = &output["oneOf"][0]["properties"]["Record"];
    assert_eq!(input["minItems"], 1);
    assert_eq!(input["maxItems"], 2);
    assert_eq!(input["prefixItems"][1]["type"], "integer");
    assert_eq!(output["minItems"], 3);
    assert_eq!(output["prefixItems"][1]["type"], "boolean");
}

#[test]
fn conditional_tuple_positions_preserve_the_types_that_follow() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", content = "data")]
    enum Message {
        Sample(
            String,
            #[serde(skip_serializing_if = "Option::is_none")] Option<bool>,
            u32,
        ),
        Tail(
            String,
            #[serde(default, skip_serializing_if = "Vec::is_empty")] Vec<u32>,
        ),
    }

    for (flag, data) in [(None, json!(["x", 2])), (Some(true), json!(["x", true, 2]))] {
        assert_eq!(
            serde_json::to_value(Message::Sample("x".into(), flag, 2)).unwrap(),
            json!({"kind":"Sample","data":data})
        );
    }
    let short: Message = serde_json::from_value(json!({"kind":"Tail","data":["x"]})).unwrap();
    assert_eq!(
        serde_json::to_value(short).unwrap(),
        json!({"kind":"Tail","data":["x"]})
    );
    assert!(serde_json::from_value::<Message>(json!({"kind":"Sample","data":["x",2]})).is_err());
    let input = serde_json::to_value(Message::input_schema()).unwrap();
    let output = serde_json::to_value(Message::output_schema()).unwrap();
    let at = "/oneOf/0/properties/data";
    assert_eq!(input.pointer(at).unwrap()["minItems"], 3);
    let alternatives = &output.pointer(at).unwrap()["oneOf"];
    assert_eq!(alternatives[0]["minItems"], 3);
    assert_eq!(alternatives[0]["prefixItems"][2]["type"], "integer");
    assert_eq!(alternatives[1]["minItems"], 2);
    assert_eq!(alternatives[1]["prefixItems"][1]["type"], "integer");
    for spec in [input, output] {
        let tail = &spec["oneOf"][1]["properties"]["data"];
        assert_eq!(tail["minItems"], 1);
        assert_eq!(tail["maxItems"], 2);
        assert_eq!(tail["prefixItems"][1]["items"]["type"], "integer");
    }
}

#[test]
fn flattened_tagged_enum_preserves_shared_fields_and_directional_alternatives() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Envelope {
        id: u32,
        #[serde(flatten)]
        action: Action,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Action {
        Send {
            #[serde(rename(deserialize = "to", serialize = "recipient"))]
            address: String,
        },
        Hold,
    }

    let value: Envelope = serde_json::from_value(json!({"id":2, "kind":"Send", "to":"ops"})).unwrap();
    assert_eq!(serde_json::to_value(value).unwrap(), json!({"id":2, "kind":"Send", "recipient":"ops"}));
    assert!(serde_json::from_value::<Envelope>(json!({"id":2, "kind":"Send"})).is_err());
    assert!(serde_json::from_value::<Envelope>(json!({"id":2, "kind":"Hold"})).is_ok());

    for (schema, field) in [(Envelope::input_schema(), "to"), (Envelope::output_schema(), "recipient")] {
        let document = serde_json::to_value(schema).unwrap();
        let parts = document["allOf"].as_array().unwrap();
        assert_eq!(parts[0]["required"], json!(["id"]));
        let variants = parts[1]["oneOf"].as_array().unwrap();
        assert_eq!(variants.len(), 2);
        assert_eq!(variants[0]["properties"]["kind"]["enum"], json!(["Send"]));
        assert_eq!(variants[0]["properties"][field]["type"], "string");
        assert!(variants[0]["required"].as_array().unwrap().contains(&json!(field)));
        assert_eq!(variants[1]["required"], json!(["kind"]));
        let restored: fastapi_openapi::Schema = serde_json::from_value(document.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), document);
    }
}

#[test]
fn flattening_an_untagged_object_union_retains_overlapping_alternatives() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(untagged)]
    enum Position {
        Pair { x: i32, y: i32 },
        Single { x: i32 },
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Marker {
        id: String,
        #[serde(flatten)]
        position: Position,
    }
    let wire = json!({"id":"a", "x":2, "y":3});
    let marker: Marker = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(marker).unwrap(), wire);
    for schema in [Marker::input_schema(), Marker::output_schema()] {
        let value = serde_json::to_value(schema).unwrap();
        let alternatives = value["allOf"][1]["anyOf"].as_array().unwrap();
        assert_eq!(alternatives[0]["required"], json!(["x", "y"]));
        assert_eq!(alternatives[1]["required"], json!(["x"]));
    }
}

#[test]
#[should_panic(expected = "duplicate flattened property label")]
fn flattened_union_detects_wire_collisions_in_individual_branches() {
    #[allow(dead_code)]
    #[derive(JsonSchema)]
    #[serde(tag = "kind")]
    enum Action {
        Tagged { label: String },
        Untagged,
    }
    #[allow(dead_code)]
    #[derive(JsonSchema)]
    struct Conflict {
        label: String,
        #[serde(flatten)]
        action: Action,
    }
    let _ = Conflict::input_schema();
}
