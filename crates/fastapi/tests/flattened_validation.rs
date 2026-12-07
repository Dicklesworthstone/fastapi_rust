//! Validate flattened models and keyed collections at their public JSON paths.

#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Deserialize, JsonSchema, Validate)]
struct Cell {
    #[serde(rename = "count")]
    #[validate(range(ge = 1))]
    quantity: u32,
}

#[derive(Deserialize, JsonSchema, Validate)]
struct Batch {
    #[serde(rename = "batch-id")]
    #[validate(range(ge = 1))]
    batch_id: u32,
    #[serde(flatten)]
    #[validate(nested)]
    groups: HashMap<String, Vec<Cell>>,
}

#[derive(Deserialize, JsonSchema, Validate)]
#[serde(tag = "type", content = "payload")]
enum Command {
    Submit {
        #[serde(flatten)]
        #[validate(nested)]
        batch: Batch,
    },
}

#[post("/commands")]
async fn commands(command: Valid<Json<Command>>) -> Json<u32> {
    let Command::Submit { batch } = command.into_inner().into_inner();
    Json(batch.batch_id)
}

#[post("/counts")]
async fn counts(items: Valid<Json<BTreeMap<String, Cell>>>) -> Json<usize> {
    Json(items.len())
}

fn locations(response: &Value) -> Vec<Value> {
    response["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["loc"].clone())
        .collect()
}

#[test]
fn flattened_enum_and_model_report_each_wire_key_and_index() {
    let client = TestClient::new(App::builder().route_entry(commands_route()).build());
    let response = client
        .post("/commands")
        .json(&json!({
            "type": "Submit",
            "payload": {
                "batch-id": 0,
                "z": [{"count": 0}],
                "body": [{"count": 1}, {"count": 0}]
            }
        }))
        .send();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        locations(&response.json().unwrap()),
        [
            json!(["body", "payload", "batch-id"]),
            json!(["body", "payload", "body", 1, "count"]),
            json!(["body", "payload", "z", 0, "count"]),
        ]
    );
    let accepted = client
        .post("/commands")
        .json(&json!({
            "type": "Submit", "payload": {"batch-id": 7, "z": [{"count": 1}]}
        }))
        .send();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(accepted.json::<u32>().unwrap(), 7);
}

#[test]
fn ordered_maps_validate_as_top_level_json_models() {
    let client = TestClient::new(App::builder().route_entry(counts_route()).build());
    let response = client
        .post("/counts")
        .json(&json!({"x.y": {"count": 0}, "2": {"count": 0}}))
        .send();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        locations(&response.json().unwrap()),
        [json!(["body", "2", "count"]), json!(["body", "x.y", "count"])]
    );
    let accepted = client.post("/counts").json(&json!({})).send();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(accepted.json::<usize>().unwrap(), 0);
}
