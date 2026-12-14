//! Compare generated field contracts with Serde after Rust resolves field types.
use fastapi_macros::JsonSchema;
use fastapi_openapi::JsonSchema as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Serialize, Deserialize, JsonSchema)]
struct NumberLabel(u32);

#[derive(Serialize, Deserialize, JsonSchema)]
struct First<T> {
    first: T,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Selection<T>(T);

mod domain {
    pub(super) use super::{First as Vec, NumberLabel as String, Selection as Option};
}

type Maybe<T> = Option<T>;

#[derive(Serialize, Deserialize, JsonSchema)]
struct Payload<T> {
    name: domain::String,
    range: domain::Vec<u32>,
    choice: domain::Option<u32>,
    detail: T,
    label: Maybe<String>,
    nested: Box<Maybe<String>>,
    counts: std::collections::BTreeMap<u32, u32>,
}

#[test]
fn resolves_field_types_before_describing_values_and_presence() {
    let sent = json!({"name":7,"range":{"first":9},"choice":11,"counts":{"2":8}});
    let decoded = serde_json::from_value::<Payload<Maybe<u32>>>(sent.clone()).unwrap();
    assert!(serde_json::from_value::<Payload<u32>>(sent.clone()).is_err());
    let mut missing = sent;
    missing.as_object_mut().unwrap().remove("choice");
    assert!(serde_json::from_value::<Payload<Maybe<u32>>>(missing).is_err());
    let received = serde_json::to_value(decoded).unwrap();
    assert_eq!(received["name"], 7);
    assert_eq!(received["range"], json!({"first":9}));
    assert!(received.get("detail").is_some_and(Value::is_null));

    let input = serde_json::to_value(Payload::<Maybe<u32>>::input_schema()).unwrap();
    assert_eq!(
        input["required"],
        json!(["name", "range", "choice", "counts"])
    );
    assert_eq!(input["properties"]["name"]["type"], "integer");
    assert_eq!(
        input["properties"]["range"]["properties"]["first"]["type"],
        "integer"
    );
    assert_eq!(input["properties"]["choice"]["type"], "integer");
    assert_eq!(
        input["properties"]["counts"]["additionalProperties"]["type"],
        "integer"
    );
    let strict = serde_json::to_value(Payload::<u32>::input_schema()).unwrap();
    assert_eq!(
        strict["required"],
        json!(["name", "range", "choice", "detail", "counts"])
    );
    let output = serde_json::to_value(Payload::<Maybe<u32>>::output_schema()).unwrap();
    assert_eq!(
        output["required"],
        json!([
            "name", "range", "choice", "detail", "label", "nested", "counts"
        ])
    );
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Labels {
    value: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Composed {
    #[serde(flatten)]
    labels: Labels,
    note: Maybe<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
enum Change {
    Patch { note: Maybe<String> },
}

#[test]
fn optional_aliases_in_flattened_structs_and_enum_payloads_follow_direction() {
    let data: Composed = serde_json::from_value(json!({"value":"a"})).unwrap();
    assert_eq!(
        serde_json::to_value(data).unwrap(),
        json!({"value":"a","note":null})
    );
    assert_eq!(
        serde_json::to_value(Composed::input_schema()).unwrap()["required"],
        json!(["value"])
    );
    assert_eq!(
        serde_json::to_value(Composed::output_schema()).unwrap()["required"],
        json!(["note", "value"])
    );

    let patch: Change = serde_json::from_value(json!({"Patch":{}})).unwrap();
    assert_eq!(
        serde_json::to_value(patch).unwrap(),
        json!({"Patch":{"note":null}})
    );
    let input = serde_json::to_value(Change::input_schema()).unwrap();
    let output = serde_json::to_value(Change::output_schema()).unwrap();
    assert!(
        input["oneOf"][0]["properties"]["Patch"]
            .get("required")
            .is_none()
    );
    assert_eq!(
        output["oneOf"][0]["properties"]["Patch"]["required"],
        json!(["note"])
    );
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
struct Transparent(Maybe<u32>);

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(from = "Maybe<u32>")]
struct Converted {
    value: u32,
}

impl From<Maybe<u32>> for Converted {
    fn from(value: Maybe<u32>) -> Self {
        Self {
            value: value.unwrap_or(42),
        }
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct Wrappers {
    transparent: Transparent,
    converted: Converted,
}

#[test]
fn omitted_fields_propagate_through_transparent_and_infallibly_converted_models() {
    let decoded: Wrappers = serde_json::from_value(json!({})).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        json!({"transparent":null,"converted":{"value":42}})
    );
    assert!(
        serde_json::to_value(Wrappers::input_schema())
            .unwrap()
            .get("required")
            .is_none()
    );
    assert_eq!(
        serde_json::to_value(Wrappers::output_schema()).unwrap()["required"],
        json!(["transparent", "converted"])
    );
}

// Evaluate the fixture's JSON Schema keywords independently of the derive's
// choice of alias-group representation. Reject unsupported keywords so these
// comparisons cannot silently succeed with partially evaluated contracts.
fn accepts(document: &Value, schema: &Value, instance: &Value) -> bool {
    if let Some(accepts) = schema.as_bool() {
        return accepts;
    }
    let object = schema.as_object().expect("schema object or boolean");
    for key in object.keys() {
        assert!(
            [
                "$ref",
                "$defs",
                "type",
                "title",
                "description",
                "format",
                "properties",
                "required",
                "additionalProperties",
                "oneOf",
                "anyOf",
                "allOf",
                "not",
                "enum",
                "items",
            ]
            .contains(&key.as_str()),
            "unsupported fixture keyword {key}"
        );
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let target = document
            .pointer(reference.strip_prefix('#').expect("local reference"))
            .expect("resolved schema reference");
        if !accepts(document, target, instance) {
            return false;
        }
    }
    if let Some(kind) = schema.get("type").and_then(Value::as_str) {
        let matches = match kind {
            "object" => instance.is_object(),
            "array" => instance.is_array(),
            "string" => instance.is_string(),
            "integer" => instance.is_i64() || instance.is_u64(),
            "number" => instance.is_number(),
            "boolean" => instance.is_boolean(),
            "null" => instance.is_null(),
            other => panic!("unsupported fixture type {other}"),
        };
        if !matches {
            return false;
        }
    }
    for (keyword, required_matches) in [("allOf", None), ("oneOf", Some(1)), ("anyOf", Some(0))] {
        if let Some(branches) = schema.get(keyword).and_then(Value::as_array) {
            let matched = branches
                .iter()
                .filter(|branch| accepts(document, branch, instance))
                .count();
            if match required_matches {
                None => matched != branches.len(),
                Some(0) => matched == 0,
                Some(count) => matched != count,
            } {
                return false;
            }
        }
    }
    if schema
        .get("not")
        .is_some_and(|not| accepts(document, not, instance))
    {
        return false;
    }
    if schema
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|values| !values.contains(instance))
    {
        return false;
    }
    accepts_members(document, schema, instance)
}

fn accepts_members(document: &Value, schema: &Value, instance: &Value) -> bool {
    if let Some(values) = instance.as_object() {
        if schema
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| {
                required
                    .iter()
                    .any(|name| !values.contains_key(name.as_str().expect("property name")))
            })
        {
            return false;
        }
        for (name, value) in values {
            let field = schema
                .get("properties")
                .and_then(|properties| properties.get(name));
            if let Some(field) = field.or_else(|| schema.get("additionalProperties"))
                && !accepts(document, field, value)
            {
                return false;
            }
        }
    }
    if let Some(values) = instance.as_array()
        && let Some(items) = schema.get("items")
        && values.iter().any(|value| !accepts(document, items, value))
    {
        return false;
    }
    true
}

fn assert_input_contract<T>(cases: &[(Value, bool)])
where
    T: serde::de::DeserializeOwned + fastapi_openapi::JsonSchema,
{
    let schema = serde_json::to_value(T::input_schema()).unwrap();
    let restored: fastapi_openapi::Schema = serde_json::from_value(schema.clone()).unwrap();
    assert_eq!(serde_json::to_value(restored).unwrap(), schema);
    for (instance, expected) in cases {
        assert_eq!(
            serde_json::from_value::<T>(instance.clone()).is_ok(),
            *expected,
            "Serde acceptance for {instance}"
        );
        assert_eq!(
            accepts(&schema, &schema, instance),
            *expected,
            "schema acceptance for {instance}: {schema}"
        );
    }
}

#[test]
fn named_field_aliases_follow_serde_presence_and_duplicates() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct AliasFields {
        #[serde(
            rename(deserialize = "name", serialize = "displayName"),
            alias = "old",
            alias = "older"
        )]
        value: String,
        #[serde(alias = "n")]
        note: Maybe<String>,
        #[serde(default, alias = "count")]
        attempts: u32,
    }

    assert_input_contract::<AliasFields>(&[
        (json!({"name":"current"}), true),
        (json!({"old":"legacy"}), true),
        (json!({"older":"legacy", "n":null, "count":2}), true),
        (json!({"old":"legacy", "note":"a", "attempts":3}), true),
        (json!({}), false),
        (json!({"name":"current", "old":"legacy"}), false),
        (json!({"old":"same", "older":"same"}), false),
        (json!({"old":"a", "note":null, "n":null}), false),
        (json!({"old":"a", "attempts":0, "count":0}), false),
        (json!({"old":3}), false),
        (json!({"old":"a", "extra":true}), false),
        (json!({"displayName":"output only"}), false),
    ]);

    let decoded: AliasFields = serde_json::from_value(json!({"older":"legacy"})).unwrap();
    let sent = serde_json::to_value(decoded).unwrap();
    assert_eq!(
        sent,
        json!({"displayName":"legacy", "note":null, "attempts":0})
    );
    let output = serde_json::to_value(AliasFields::output_schema()).unwrap();
    assert!(accepts(&output, &output, &sent));
    assert!(output.get("allOf").is_none());
    assert!(output["properties"].get("old").is_none());
    assert!(output["properties"].get("name").is_none());
    assert_eq!(
        output["required"],
        json!(["displayName", "note", "attempts"])
    );
}

fn assert_output_contract<T: Serialize + fastapi_openapi::JsonSchema>(model: &T, expected: &Value) {
    let sent = serde_json::to_value(model).unwrap();
    assert_eq!(&sent, expected);
    let schema = serde_json::to_value(T::output_schema()).unwrap();
    assert!(
        accepts(&schema, &schema, &sent),
        "output contract: {schema}"
    );
}

#[test]
fn defaulted_and_generic_aliases_keep_resolved_requiredness() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all(deserialize = "camelCase", serialize = "SCREAMING_SNAKE_CASE"))]
    struct Generic<T> {
        #[serde(alias = "old")]
        current_value: T,
    }

    #[derive(Default, Serialize, Deserialize, JsonSchema)]
    #[serde(default, deny_unknown_fields)]
    struct Defaulted {
        #[serde(alias = "old")]
        current: String,
        #[serde(alias = "count", skip_serializing)]
        retries: u32,
        #[serde(alias = "server", skip_deserializing)]
        internal: bool,
    }

    assert_input_contract::<Generic<u32>>(&[
        (json!({"old":7}), true),
        (json!({"currentValue":7}), true),
        (json!({}), false),
        (json!({"old":null}), false),
        (json!({"old":7,"currentValue":7}), false),
    ]);
    assert_input_contract::<Generic<Maybe<u32>>>(&[
        (json!({}), true),
        (json!({"old":null}), true),
        (json!({"old":7}), true),
        (json!({"old":null,"currentValue":null}), false),
    ]);
    let generic: Generic<Maybe<u32>> = serde_json::from_value(json!({})).unwrap();
    assert_output_contract(&generic, &json!({"CURRENT_VALUE":null}));

    assert_input_contract::<Defaulted>(&[
        (json!({}), true),
        (json!({"old":"a", "count":2}), true),
        (json!({"old":"a", "current":"a"}), false),
        (json!({"retries":1,"count":1}), false),
        (json!({"old":null}), false),
        (json!({"server":true}), false),
    ]);
    let defaulted: Defaulted = serde_json::from_value(json!({"old":"a","count":2})).unwrap();
    assert_eq!(defaulted.retries, 2);
    assert_output_contract(&defaulted, &json!({"current":"a","internal":false}));
}

#[test]
fn flattened_alias_groups_survive_maps_and_nested_composition() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Inner {
        #[serde(alias = "old")]
        current: String,
        #[serde(alias = "memo")]
        note: Option<String>,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Envelope {
        #[serde(alias = "number")]
        id: u32,
        #[serde(flatten)]
        inner: Inner,
    }

    #[derive(Serialize, Deserialize, JsonSchema)]
    struct WithMap {
        #[serde(alias = "old")]
        current: String,
        #[serde(flatten)]
        counters: std::collections::BTreeMap<String, u32>,
    }

    assert_input_contract::<Envelope>(&[
        (json!({"number":1,"old":"a"}), true),
        (json!({"id":1,"current":"a","memo":null}), true),
        (json!({"number":1}), false),
        (json!({"id":1,"number":1,"old":"a"}), false),
        (json!({"id":1,"old":"a","current":"a"}), false),
        (json!({"id":1,"old":"a","note":null,"memo":null}), false),
    ]);
    let value: Envelope = serde_json::from_value(json!({"number":1,"old":"a"})).unwrap();
    assert_output_contract(&value, &json!({"id":1,"current":"a","note":null}));
    let input = serde_json::to_value(Envelope::input_schema()).unwrap();
    assert_eq!(input["type"], "object");
    assert_eq!(input["allOf"].as_array().unwrap().len(), 3);
    assert_eq!(input["properties"]["old"], input["properties"]["current"]);

    assert_input_contract::<WithMap>(&[
        (json!({"old":"a","success":2}), true),
        (json!({"current":"a"}), true),
        (json!({"old":"a","current":"a","success":2}), false),
        (json!({"old":"a","success":"wrong type"}), false),
        (json!({"success":2}), false),
    ]);
}

#[test]
fn enum_field_aliases_follow_all_serde_tagging_modes() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    enum External {
        Data {
            #[serde(alias = "old")]
            value: String,
        },
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", deny_unknown_fields)]
    enum Internal {
        Data {
            #[serde(alias = "old")]
            value: String,
        },
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind", content = "payload", deny_unknown_fields)]
    enum Adjacent {
        Data {
            #[serde(alias = "old")]
            value: String,
        },
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(untagged, deny_unknown_fields)]
    enum Untagged {
        Data {
            #[serde(alias = "old")]
            value: String,
        },
    }

    assert_input_contract::<External>(&[
        (json!({"Data":{"old":"a"}}), true),
        (json!({"Data":{"value":"a"}}), true),
        (json!({"Data":{}}), false),
        (json!({"Data":{"old":"a","value":"a"}}), false),
        (json!({"Data":{"old":"a","extra":1}}), false),
    ]);
    assert_input_contract::<Internal>(&[
        (json!({"kind":"Data","old":"a"}), true),
        (json!({"kind":"Data","value":"a"}), true),
        (json!({"kind":"Data"}), false),
        (json!({"kind":"Data","old":"a","value":"a"}), false),
        (json!({"kind":"Data","old":"a","extra":1}), false),
    ]);
    assert_input_contract::<Adjacent>(&[
        (json!({"kind":"Data","payload":{"old":"a"}}), true),
        (json!({"kind":"Data","payload":{"value":"a"}}), true),
        (json!({"kind":"Data","payload":{}}), false),
        (
            json!({"kind":"Data","payload":{"old":"a","value":"a"}}),
            false,
        ),
        (
            json!({"kind":"Data","payload":{"old":"a","extra":1}}),
            false,
        ),
    ]);
    assert_input_contract::<Untagged>(&[
        (json!({"old":"a"}), true),
        (json!({"value":"a"}), true),
        (json!({}), false),
        (json!({"old":"a","value":"a"}), false),
        (json!({"old":"a","extra":1}), false),
    ]);
    assert_output_contract(
        &External::Data { value: "a".into() },
        &json!({"Data":{"value":"a"}}),
    );
    assert_output_contract(
        &Internal::Data { value: "a".into() },
        &json!({"kind":"Data","value":"a"}),
    );
    assert_output_contract(
        &Adjacent::Data { value: "a".into() },
        &json!({"kind":"Data","payload":{"value":"a"}}),
    );
    assert_output_contract(&Untagged::Data { value: "a".into() }, &json!({"value":"a"}));
}

#[test]
fn recursive_alias_groups_keep_reference_scope_on_roundtrip() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Node<T> {
        #[serde(alias = "payload")]
        value: T,
        #[serde(alias = "child")]
        next: Option<Box<Node<T>>>,
    }

    assert_input_contract::<Node<u32>>(&[
        (json!({"payload":1}), true),
        (json!({"value":1,"child":{"payload":2}}), true),
        (json!({"payload":1,"next":null}), true),
        (json!({"payload":1,"value":1}), false),
        (json!({"payload":1,"next":null,"child":null}), false),
        (json!({"payload":1,"child":{"value":2,"payload":2}}), false),
        (json!({"payload":1,"child":{}}), false),
    ]);
    let data: Node<u32> =
        serde_json::from_value(json!({"payload":1,"child":{"payload":2}})).unwrap();
    assert_output_contract(&data, &json!({"value":1,"next":{"value":2,"next":null}}));
    let schema = Node::<u32>::input_schema();
    let restored: fastapi_openapi::Schema =
        serde_json::from_value(serde_json::to_value(schema).unwrap()).unwrap();
    assert!(matches!(
        restored,
        fastapi_openapi::Schema::WithDefinitions(_)
    ));
}

#[test]
fn alias_names_conflicting_with_flattened_properties_are_rejected() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Inner {
        #[serde(alias = "old")]
        value: String,
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Parent {
        old: u32,
        #[serde(flatten)]
        inner: Inner,
    }
    assert!(std::panic::catch_unwind(Parent::input_schema).is_err());
    // Output has no alias collision and retains both real serialized fields.
    let output = serde_json::to_value(Parent::output_schema()).unwrap();
    assert_eq!(output["properties"]["old"]["type"], "integer");
    assert_eq!(output["properties"]["value"]["type"], "string");
}

#[test]
fn repeated_input_aliases_do_not_create_ambiguous_schema_branches() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Repeated {
        #[serde(alias = "value", alias = "legacy")]
        value: String,
    }
    assert_input_contract::<Repeated>(&[
        (json!({"value":"a"}), true),
        (json!({"legacy":"a"}), true),
        (json!({"value":"a","legacy":"a"}), false),
        (json!({}), false),
    ]);
    let repeated = Repeated::output_schema()
        .with_property_aliases(&[("value", &["value", "legacy", "legacy"])]);
    assert_eq!(
        serde_json::to_value(repeated).unwrap(),
        serde_json::to_value(Repeated::input_schema()).unwrap()
    );
}

#[test]
fn internally_tagged_alias_models_preserve_closed_and_flattened_payloads() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct Closed {
        #[serde(alias = "old")]
        value: String,
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Newtype {
        Data(Closed),
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Open {
        #[serde(alias = "old")]
        value: String,
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Flattened {
        Data {
            #[serde(alias = "seq")]
            sequence: u32,
            #[serde(flatten)]
            inner: Open,
        },
    }
    assert_input_contract::<Newtype>(&[
        (json!({"kind":"Data","old":"a"}), true),
        (json!({"kind":"Data","value":"a"}), true),
        (json!({"kind":"Data"}), false),
        (json!({"kind":"Data","old":"a","value":"a"}), false),
        (json!({"kind":"Data","old":"a","extra":1}), false),
    ]);
    assert_output_contract(
        &Newtype::Data(Closed { value: "a".into() }),
        &json!({"kind":"Data","value":"a"}),
    );
    assert_input_contract::<Flattened>(&[
        (json!({"kind":"Data","seq":1,"old":"a"}), true),
        (
            json!({"kind":"Data","sequence":1,"value":"a","extra":2}),
            true,
        ),
        (json!({"kind":"Data","old":"a"}), false),
        (json!({"kind":"Data","seq":1,"sequence":1,"old":"a"}), false),
        (json!({"kind":"Data","seq":1,"value":"a","old":"a"}), false),
    ]);
}

#[test]
fn parent_aliases_compose_before_flattening_independent_enum_branches() {
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "kind")]
    enum Choice {
        Count {
            #[serde(alias = "n")]
            number: u32,
        },
        Label {
            text: String,
        },
    }
    #[derive(Serialize, Deserialize, JsonSchema)]
    struct Envelope {
        #[serde(alias = "identifier")]
        id: u32,
        #[serde(flatten)]
        choice: Choice,
    }
    assert_input_contract::<Envelope>(&[
        (json!({"identifier":1,"kind":"Count","n":2}), true),
        (json!({"id":1,"kind":"Count","number":2}), true),
        (json!({"identifier":1,"kind":"Label","text":"a"}), true),
        (json!({"kind":"Label","text":"a"}), false),
        (
            json!({"id":1,"identifier":1,"kind":"Label","text":"a"}),
            false,
        ),
        (json!({"id":1,"kind":"Count","n":2,"number":2}), false),
    ]);
    let model: Envelope =
        serde_json::from_value(json!({"identifier":1,"kind":"Count","n":2})).unwrap();
    assert_output_contract(&model, &json!({"id":1,"kind":"Count","number":2}));
}
