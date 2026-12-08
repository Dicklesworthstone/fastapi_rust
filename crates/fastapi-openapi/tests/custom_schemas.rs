//! Public custom-schema contracts must survive loading and OpenAPI composition.
use fastapi_openapi::{JsonSchema, OpenApi, OpenApiBuilder, Schema, SchemaGenerator};
use fastapi_router::Route;
use fastapi_types::Method;
use serde_json::{Value, json};

fn schema(value: Value) -> Schema {
    serde_json::from_value(value).expect("a schema object or boolean")
}

fn imported<T: JsonSchema>() -> Value {
    let generator = SchemaGenerator::for_openapi();
    let root = generator.subschema::<T>();
    json!({"schema": root, "components": {"schemas": generator.into_schemas()}})
}

fn target<'a>(document: &'a Value, reference: &Value) -> &'a Value {
    let reference = reference.as_str().expect("reference string");
    document
        .pointer(reference.strip_prefix('#').expect("local reference"))
        .unwrap_or_else(|| panic!("unresolved reference {reference}"))
}

#[test]
fn valid_schema_keywords_and_type_unions_round_trip_without_weakening() {
    let cases = [
        json!({}),
        json!({"type": ["string", "null"], "minLength": 2}),
        json!({"type": "array"}),
        json!({"items": {"type": "string"}}),
        json!({"properties": {"id": {"type": "integer"}}, "required": ["id"]}),
        json!({"$ref": "#/components/schemas/Name", "maxLength": 8, "description": "Short name"}),
        json!({"anyOf": [{"type": "string"}, {"type": "null"}], "not": {"const": "reserved"}}),
        json!({"oneOf": [{"const": 1}, {"const": "one"}], "description": "Two choices"}),
        json!({"allOf": [{"type": "object"}], "unevaluatedProperties": false}),
        json!({"type": "integer", "enum": [1, 2, 9_007_199_254_740_993u64]}),
        json!({"enum": [null, true, {"$ref": "ordinary instance data"}]}),
        json!({"prefixItems": [{"type": "string"}], "items": false}),
        json!({"type": "string", "nullable": true}),
        json!({"type": "string", "title": "Name", "default": "guest", "readOnly": true}),
        json!({"type": "object", "dependentRequired": {"card": ["address"]}, "minProperties": 1}),
        json!({"type": "array", "items": true, "contains": {"const": 7}, "uniqueItems": true}),
        json!({"type": "string", "minLength": 1.0}),
        json!({"type": "array", "items": true, "maxItems": 1e30}),
        json!({"allOf": [{"type": "object"}], "minProperties": u128::MAX}),
        json!({"type": "array", "prefixItems": [true], "minItems": 0.0, "maxItems": u128::MAX}),
        json!({"type": "string", "x-contract": {"$ref": "not a schema reference"}}),
    ];
    for original in cases {
        let decoded = schema(original.clone());
        let encoded = serde_json::to_value(&decoded).unwrap();
        assert_eq!(encoded, original);
        assert_eq!(serde_json::to_value(schema(encoded)).unwrap(), original);
    }
    for boolean in [false, true] {
        assert_eq!(
            serde_json::to_value(schema(json!(boolean))).unwrap(),
            boolean
        );
    }
    for invalid in [Value::Null, json!(3), json!("string"), json!([])] {
        assert!(serde_json::from_value::<Schema>(invalid).is_err());
    }
}

#[test]
fn ordinary_shapes_retain_the_public_typed_variants() {
    assert!(matches!(
        schema(json!({"type": "integer", "minimum": 3})),
        Schema::Primitive(_)
    ));
    assert!(matches!(
        schema(json!({"type": "object", "properties": {"id": {"type": "integer"}}})),
        Schema::Object(_)
    ));
    assert!(matches!(
        schema(json!({"type": "array", "items": {"type": "string"}})),
        Schema::Array(_)
    ));
    assert!(matches!(
        schema(json!({"type": "array", "prefixItems": [true], "minItems": 1, "maxItems": 1})),
        Schema::Tuple(_)
    ));
    assert!(matches!(
        schema(json!({"$ref": "#/components/schemas/Name"})),
        Schema::Ref(_)
    ));
    assert!(matches!(
        schema(json!({"type": "string", "enum": ["a", "b"]})),
        Schema::Enum(_)
    ));
    assert!(matches!(
        schema(json!({"allOf": [{"type": "number"}], "minimum": 3})),
        Schema::AllOf(_)
    ));
    assert!(matches!(
        schema(json!({"anyOf": [true, false]})),
        Schema::AnyOf(_)
    ));
    assert!(matches!(
        schema(json!({"oneOf": [true, false]})),
        Schema::OneOf(_)
    ));
    assert!(matches!(
        schema(json!({"$ref": "#/components/schemas/Name", "maxLength": 5})),
        Schema::Raw(_)
    ));
}

struct ExternalContract;

impl JsonSchema for ExternalContract {
    fn schema() -> Schema {
        schema(json!({
            "$defs": {
                "Name": {"type": ["string", "null"], "minLength": 2},
                "Record": {
                    "type": "object",
                    "properties": {"name": {"$ref": "#/$defs/Name", "maxLength": 20}},
                    "required": ["name"],
                    "unevaluatedProperties": false
                }
            },
            "$ref": "#/$defs/Record",
            "description": "The complete public contract",
            "default": {"$ref": "#/$defs/this-is-instance-data"}
        }))
    }
}

#[test]
fn manual_contracts_reach_real_request_and_response_documents() {
    let generator = SchemaGenerator::for_openapi();
    let contract = generator.subschema::<ExternalContract>();
    let mut builder = OpenApiBuilder::new("Custom contracts", "1").schema("Payload", contract);
    for (name, definition) in generator.into_schemas() {
        builder.registry().register(name, definition);
    }
    builder.add_route(
        &Route::new(Method::Post, "/records")
            .request_body("Payload", "application/json", true)
            .response(201, "Payload", "Created"),
    );
    let wire = serde_json::to_value(builder.build()).unwrap();
    let operation = &wire["paths"]["/records"]["post"];
    for media in [
        &operation["requestBody"]["content"]["application/json"],
        &operation["responses"]["201"]["content"]["application/json"],
    ] {
        let payload = target(&wire, &media["schema"]["$ref"]);
        assert_eq!(payload["description"], "The complete public contract");
        assert_eq!(payload["default"]["$ref"], "#/$defs/this-is-instance-data");
        let record = target(&wire, &payload["$ref"]);
        assert_eq!(record["unevaluatedProperties"], false);
        assert_eq!(record["properties"]["name"]["maxLength"], 20);
        let name = target(&wire, &record["properties"]["name"]["$ref"]);
        assert_eq!(name, &json!({"type": ["string", "null"], "minLength": 2}));
    }
    let loaded: OpenApi = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(loaded).unwrap(), wire);
}

struct KeywordGraph;

impl JsonSchema for KeywordGraph {
    fn schema() -> Schema {
        schema(json!({
            "$defs": {
                "Value": {"type": "string"},
                "Branch": {
                    "$defs": {"Value": {"type": "integer"}},
                    "properties": {
                        "global": {"$ref": "#/$defs/Value"},
                        "nested": {"$ref": "#/$defs/Branch/$defs/Value"}
                    }
                }
            },
            "type": "object",
            "properties": {"field": {"$ref": "#/$defs/Value", "minLength": 1}},
            "patternProperties": {"^x-": {"$ref": "#/$defs/Value"}},
            "dependentSchemas": {"flag": {"$ref": "#/$defs/Value"}},
            "additionalProperties": {"$ref": "#/$defs/Value"},
            "unevaluatedProperties": {"$ref": "#/$defs/Value"},
            "propertyNames": {"$ref": "#/$defs/Value"},
            "contains": {"$ref": "#/$defs/Value"},
            "items": {"$ref": "#/$defs/Value"},
            "unevaluatedItems": {"$ref": "#/$defs/Value"},
            "contentSchema": {"$ref": "#/$defs/Value"},
            "not": {"$ref": "#/$defs/Value"},
            "if": {"$ref": "#/$defs/Value"},
            "then": {"$ref": "#/$defs/Value"},
            "else": {"$ref": "#/$defs/Value"},
            "prefixItems": [{"$ref": "#/$defs/Value"}],
            "allOf": [{"$ref": "#/$defs/Value"}],
            "anyOf": [{"$ref": "#/$defs/Value"}],
            "oneOf": [{"$dynamicRef": "#/$defs/Value"}],
            "discriminator": {"propertyName": "kind", "mapping": {"local": "#/$defs/Value", "bare": "Value"}},
            "default": {"$ref": "#/$defs/instance", "$defs": {"fake": false}},
            "examples": [{"items": {"$ref": "#/$defs/instance"}}],
            "enum": [{"$ref": "#/$defs/instance"}],
            "const": {"$ref": "#/$defs/instance"},
            "x-payload": {"properties": {"$ref": "#/$defs/instance"}}
        }))
    }
}

#[test]
fn imports_schema_keywords_without_rewriting_instance_data_or_nested_scopes() {
    let original = serde_json::to_value(KeywordGraph::schema()).unwrap();
    let document = imported::<KeywordGraph>();
    let root = &document["schema"];
    for path in [
        "/properties/field/$ref",
        "/patternProperties/^x-/$ref",
        "/dependentSchemas/flag/$ref",
        "/additionalProperties/$ref",
        "/unevaluatedProperties/$ref",
        "/propertyNames/$ref",
        "/contains/$ref",
        "/items/$ref",
        "/unevaluatedItems/$ref",
        "/contentSchema/$ref",
        "/not/$ref",
        "/if/$ref",
        "/then/$ref",
        "/else/$ref",
        "/prefixItems/0/$ref",
        "/allOf/0/$ref",
        "/anyOf/0/$ref",
        "/oneOf/0/$dynamicRef",
        "/discriminator/mapping/local",
    ] {
        assert_eq!(
            target(&document, root.pointer(path).unwrap()),
            &json!({"type": "string"}),
            "{path}"
        );
    }
    for keyword in ["default", "examples", "enum", "const", "x-payload"] {
        assert_eq!(
            root[keyword], original[keyword],
            "instance data under {keyword}"
        );
    }
    assert_eq!(root["discriminator"]["mapping"]["bare"], "Value");
    assert!(root.get("$defs").is_none());
    let branch = &document["components"]["schemas"]["Branch"];
    assert_eq!(branch["$defs"]["Value"], json!({"type": "integer"}));
    assert_eq!(
        target(&document, &branch["properties"]["global"]["$ref"])["type"],
        "string"
    );
    assert_eq!(
        target(&document, &branch["properties"]["nested"]["$ref"])["type"],
        "integer"
    );
    assert_eq!(
        document["components"]["schemas"].as_object().unwrap().len(),
        2
    );
}

struct IdentifiedResource;

impl JsonSchema for IdentifiedResource {
    fn schema() -> Schema {
        schema(json!({
            "$id": "https://example.test/schemas/outer.json",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$dynamicAnchor": "outer",
            "$defs": {
                "Value": {"type": ["string", "null"]},
                "Embedded": {
                    "$id": "embedded.json", "$anchor": "node",
                    "$defs": {"Value": {"type": "integer"}},
                    "anyOf": [{"$ref": "#/$defs/Value"}, {"$ref": "#node"}]
                }
            },
            "$ref": "#/$defs/Value",
            "description": "An independently identified resource"
        }))
    }
}

#[test]
fn identified_resources_keep_their_definitions_and_reference_scope() {
    let original = serde_json::to_value(IdentifiedResource::schema()).unwrap();
    let document = imported::<IdentifiedResource>();
    assert_eq!(document["schema"], original);
    assert_eq!(document["components"]["schemas"], json!({}));
    assert_eq!(
        serde_json::to_value(IdentifiedResource::input_schema()).unwrap(),
        original
    );
}

struct AnonymousAnchor;

impl JsonSchema for AnonymousAnchor {
    fn schema() -> Schema {
        schema(json!({
            "type": "object",
            "properties": {"name": {"$anchor": "name", "type": "string"}},
            "additionalProperties": {"$ref": "#name"}
        }))
    }
}

struct AnonymousDynamicAnchor;

impl JsonSchema for AnonymousDynamicAnchor {
    fn schema() -> Schema {
        schema(json!({
            "$dynamicAnchor": "node",
            "type": "object",
            "properties": {"child": {"$dynamicRef": "#node"}}
        }))
    }
}

#[test]
fn anonymous_anchors_round_trip_but_need_identity_for_automatic_composition() {
    for original in [AnonymousAnchor::schema(), AnonymousDynamicAnchor::schema()] {
        let original = serde_json::to_value(original).unwrap();
        assert_eq!(
            serde_json::to_value(schema(original.clone())).unwrap(),
            original
        );
    }
    let imports: [fn() -> Value; 2] = [
        imported::<AnonymousAnchor>,
        imported::<AnonymousDynamicAnchor>,
    ];
    for import in imports {
        let error = std::panic::catch_unwind(import)
            .expect_err("anonymous anchors cannot be merged into another resource");
        let message = error
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| error.downcast_ref::<String>().map(String::as_str))
            .expect("descriptive composition error");
        assert!(message.contains("explicit $id on the resource root"));
    }
}

struct MixedResources;

impl JsonSchema for MixedResources {
    fn schema() -> Schema {
        schema(json!({
            "$defs": {
                "Value": {"type": "string"},
                "Embedded": serde_json::to_value(IdentifiedResource::schema()).unwrap()
            },
            "anyOf": [
                {"$ref": "#/$defs/Value"},
                {"$ref": "#/$defs/Embedded"},
                {"$ref": "other.json#/$defs/Value"},
                {"$ref": "#/components/schemas/External"},
                {"$ref": "#external-anchor"}
            ]
        }))
    }
}

#[test]
fn importing_outer_definitions_does_not_rebase_embedded_or_external_resources() {
    let document = imported::<MixedResources>();
    assert_eq!(
        target(&document, &document["schema"]["anyOf"][0]["$ref"])["type"],
        "string"
    );
    assert_eq!(
        target(&document, &document["schema"]["anyOf"][1]["$ref"]),
        &serde_json::to_value(IdentifiedResource::schema()).unwrap()
    );
    assert_eq!(
        document["schema"]["anyOf"][2]["$ref"],
        "other.json#/$defs/Value"
    );
    assert_eq!(
        document["schema"]["anyOf"][3]["$ref"],
        "#/components/schemas/External"
    );
    assert_eq!(document["schema"]["anyOf"][4]["$ref"], "#external-anchor");
}

struct RootPointers;

impl JsonSchema for RootPointers {
    fn schema() -> Schema {
        schema(json!({
            "$defs": {"Local": {"type": "integer"}},
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "alias": {"$ref": "#/properties/name"},
                "child": {"anyOf": [{"$ref": "#"}, {"type": "null"}]},
                "empty_reference": {"$ref": ""},
                "local": {"$ref": "#/$defs/Local"}
            },
            "required": ["name"],
            "unevaluatedProperties": false
        }))
    }
}

#[test]
fn root_relative_and_recursive_pointers_stay_resolvable_after_embedding() {
    let generator = SchemaGenerator::for_openapi();
    let first = generator.subschema::<RootPointers>();
    let second = generator.subschema::<RootPointers>();
    assert_eq!(
        serde_json::to_value(&first).unwrap(),
        serde_json::to_value(second).unwrap()
    );
    let document = json!({"schema": first, "components": {"schemas": generator.into_schemas()}});
    let root = target(&document, &document["schema"]["$ref"]);
    assert_eq!(
        target(&document, &root["properties"]["alias"]["$ref"]),
        &json!({"type": "string"})
    );
    assert_eq!(
        target(&document, &root["properties"]["child"]["anyOf"][0]["$ref"]),
        root
    );
    assert_eq!(
        target(&document, &root["properties"]["empty_reference"]["$ref"]),
        root
    );
    assert_eq!(
        target(&document, &root["properties"]["local"]["$ref"]),
        &json!({"type": "integer"})
    );
    assert_eq!(root["required"], json!(["name"]));
    assert_eq!(root["unevaluatedProperties"], false);
    assert_eq!(
        document["components"]["schemas"].as_object().unwrap().len(),
        1
    );

    let standalone = serde_json::to_value(RootPointers::input_schema()).unwrap();
    let root = target(&standalone, &standalone["$ref"]);
    assert_eq!(
        target(
            &standalone,
            &root["properties"]["child"]["anyOf"][0]["$ref"]
        ),
        root
    );
    assert_eq!(
        target(&standalone, &root["properties"]["local"]["$ref"])["type"],
        "integer"
    );
}

struct EscapedNames;

impl JsonSchema for EscapedNames {
    fn schema() -> Schema {
        schema(json!({
            "$defs": {
                "a/b": {"type": "string"},
                "a~b": {"type": "integer"},
                "sp ace": {"type": "boolean"},
                "雪": {"const": "snow"},
                "": {"type": "null"},
                "__fastapi_definition__612F62": {"const": "reserved prefix"}
            },
            "anyOf": [
                {"$ref": "#/%24defs/a~1b"}, {"$ref": "#/$defs/a~0b"},
                {"$ref": "#/$defs/sp%20ace"}, {"$ref": "#/$defs/%E9%9B%AA"},
                {"$ref": "#/$defs/"}, {"$ref": "#/$defs/__fastapi_definition__612F62"}
            ]
        }))
    }
}

#[test]
fn definition_names_follow_json_pointer_and_uri_fragment_rules() {
    let document = imported::<EscapedNames>();
    let expected = [
        json!({"type": "string"}),
        json!({"type": "integer"}),
        json!({"type": "boolean"}),
        json!({"const": "snow"}),
        json!({"type": "null"}),
        json!({"const": "reserved prefix"}),
    ];
    for (branch, expected) in document["schema"]["anyOf"]
        .as_array()
        .unwrap()
        .iter()
        .zip(expected)
    {
        assert_eq!(target(&document, &branch["$ref"]), &expected);
    }
    let definitions = document["components"]["schemas"].as_object().unwrap();
    assert_eq!(definitions.len(), 6);
    assert!(definitions.keys().all(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    }));

    let standalone = serde_json::to_value(EscapedNames::input_schema()).unwrap();
    for branch in standalone["anyOf"].as_array().unwrap() {
        assert!(target(&standalone, &branch["$ref"]).is_object());
    }
}

#[test]
fn raw_contracts_keep_existing_constraints_when_composed() {
    let original =
        json!({"type": ["string", "null"], "maxLength": 10, "description": "Nullable name"});
    let constrained =
        schema(original.clone()).with_constraints(fastapi_openapi::SchemaConstraints {
            max_length: Some(5),
            ..Default::default()
        });
    let wire = serde_json::to_value(constrained).unwrap();
    assert_eq!(wire["allOf"][0], original);
    assert_eq!(wire["maxLength"], 5);
    assert_eq!(serde_json::to_value(schema(wire.clone())).unwrap(), wire);
}
