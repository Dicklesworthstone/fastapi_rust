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
