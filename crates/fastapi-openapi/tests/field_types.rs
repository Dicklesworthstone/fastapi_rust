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
