//! Named route inputs share extraction and OpenAPI with the explicit wrappers.
#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use serde_json::{Value, json};

#[get("/lookup/{id}")]
async fn lookup(
    id: u32,
    #[query(alias = "tag")] labels: Vec<String>,
    #[header] x_generation: u32,
    #[header(alias = "X-Weight")] weights: Option<Vec<i32>>,
    #[cookie(alias = "batch-id")] batch: Option<u32>,
) -> Json<String> {
    Json(format!(
        "{id}/{labels:?}/{x_generation}/{weights:?}/{batch:?}"
    ))
}

fn client() -> TestClient<App> {
    TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(lookup_route())
            .build(),
    )
}

#[test]
fn binds_aliases_and_preserves_optional_absence() {
    // The public Rust signature still takes the declared types for direct calls.
    let _direct = lookup(1, vec!["one".into()], 2, None, None);
    let client = client();
    let response = client
        .get("/lookup/5?tag=one&tag=two")
        .header_str("x-generation", "7")
        .header_str("x-weight", "-1")
        .header_str("X-Weight", "3")
        .header_str("cookie", "batch-id=9")
        .send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<String>().unwrap(),
        r#"5/["one", "two"]/7/Some([-1, 3])/Some(9)"#
    );
    let absent = client
        .get("/lookup/5?tag=one")
        .header_str("x-generation", "8")
        .send();
    assert_eq!(absent.json::<String>().unwrap(), r#"5/["one"]/8/None/None"#);
}

#[test]
fn collects_original_typed_rejections_in_parameter_order() {
    let response = client()
        .get("/lookup/no?labels=wrong-key")
        .header_str("x-generation", "NaN")
        .header_str("x-weight", "5")
        .header_str("x-weight", "abc")
        .header_str("cookie", "batch-id=bad")
        .send();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = response.json::<Value>().unwrap();
    let locations: Vec<_> = body["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| &error["loc"])
        .collect();
    assert_eq!(
        json!(locations),
        json!([
            ["path", "id"],
            ["query", "tag"],
            ["header", "x-generation"],
            ["header", "X-Weight", 1],
            ["cookie", "batch-id"]
        ])
    );
}

#[test]
fn describes_wire_names_array_types_and_required_inputs() {
    let spec: Value = client().get("/openapi.json").send().json().unwrap();
    let operation = &spec["paths"]["/lookup/{id}"]["get"];
    let params = operation["parameters"].as_array().unwrap();
    assert_eq!(params.len(), 5);
    for (source, name, ty, required) in [
        ("path", "id", "integer", true),
        ("query", "tag", "array", true),
        ("header", "x-generation", "integer", true),
        ("header", "X-Weight", "array", false),
        ("cookie", "batch-id", "integer", false),
    ] {
        let parameter = params
            .iter()
            .find(|p| p["in"] == source && p["name"] == name)
            .unwrap();
        assert_eq!(parameter["schema"]["type"], ty);
        assert_eq!(parameter["required"].as_bool().unwrap_or(false), required);
    }
    assert!(operation["responses"]["422"].is_object());
}
