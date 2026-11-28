//! Verify independently instantiated model schemas in the served specification.
#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use serde_json::{Value, json};

#[derive(JsonSchema, Serialize, Deserialize)]
struct Page<T>
where
    T: Clone,
{
    items: Vec<T>,
    next: Option<String>,
}

#[derive(JsonSchema, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Product {
    name: ProductName,
}

#[derive(JsonSchema, Serialize, Deserialize, Clone)]
struct ProductName(String);

#[derive(JsonSchema, Serialize, Deserialize)]
struct Pair<T>(T, u32);

#[derive(JsonSchema, Serialize, Deserialize)]
struct Empty;

#[derive(JsonSchema, Serialize)]
struct EmptyTuple();

#[derive(JsonSchema, Serialize, Deserialize)]
#[serde(untagged)]
enum Search<T: Clone> {
    Many(Page<T>),
    One(T),
}

#[post("/products")]
async fn products(_cx: &Cx, body: Json<Search<Product>>) -> Json<Search<Product>> {
    body
}

#[post("/counts")]
async fn counts(_cx: &Cx, body: Json<Page<u32>>) -> Json<Page<u32>> {
    body
}

#[post("/sample")]
async fn sample(_cx: &Cx, body: Json<([u32; 2], bool)>) -> Json<([u32; 2], bool)> {
    body
}

#[test]
fn tuple_endpoint_publishes_and_enforces_fixed_array_length() {
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(sample_route())
            .build(),
    );
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let op = &spec["paths"]["/sample"]["post"];
    let schema = &op["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(schema["maxItems"], 2);
    assert_eq!(schema["prefixItems"][0]["minItems"], 2);
    assert_eq!(schema["prefixItems"][0]["maxItems"], 2);
    assert_eq!(schema["prefixItems"][1]["type"], "boolean");
    assert_eq!(
        op["responses"]["200"]["content"]["application/json"]["schema"],
        *schema
    );
    let body = json!([[1, 2], true]);
    assert_eq!(
        client
            .post("/sample")
            .json(&body)
            .send()
            .json::<Value>()
            .unwrap(),
        body
    );
    assert_eq!(
        client
            .post("/sample")
            .json(&json!([[1], true]))
            .send()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[test]
fn generic_structs_and_enums_keep_the_concrete_type_in_each_route() {
    let app = App::builder()
        .openapi(fastapi_rust::OpenApiConfig::new())
        .route_entry(products_route())
        .route_entry(counts_route())
        .build();
    let client = TestClient::new(app);
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let products = &spec["paths"]["/products"]["post"];
    let product_schema = &products["requestBody"]["content"]["application/json"]["schema"];
    let counts = &spec["paths"]["/counts"]["post"];
    let count_schema = &counts["requestBody"]["content"]["application/json"]["schema"];
    let product_items = &product_schema["anyOf"][0]["properties"]["items"]["items"];
    assert_eq!(product_items["properties"]["name"]["type"], "string");
    assert_eq!(
        product_schema["anyOf"][1]["properties"]["name"]["type"],
        "string"
    );
    assert_eq!(
        count_schema["properties"]["items"]["items"]["type"],
        "integer"
    );
    assert_eq!(count_schema["required"], json!(["items"]));
    assert_eq!(
        counts["responses"]["200"]["content"]["application/json"]["schema"],
        *count_schema
    );
    assert_eq!(
        products["responses"]["200"]["content"]["application/json"]["schema"],
        *product_schema
    );
    for (path, body) in [
        ("/counts", json!({"items":[1,2], "next":null})),
        (
            "/products",
            json!({"items":[{"name":"wrench"}], "next":null}),
        ),
    ] {
        let response = client.post(path).json(&body).send();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.json::<Value>().unwrap(), body);
    }
}

#[test]
fn positional_and_unit_models_match_serde() {
    use fastapi_openapi::JsonSchema as _;
    let pair = serde_json::to_value(Pair::<String>::schema()).unwrap();
    assert_eq!(pair["type"], "array");
    assert_eq!(pair["minItems"], 2);
    assert_eq!(pair["maxItems"], 2);
    assert_eq!(pair["prefixItems"][0]["type"], "string");
    assert_eq!(pair["prefixItems"][1]["type"], "integer");
    assert_eq!(
        serde_json::to_value(Pair("a".to_owned(), 2)).unwrap(),
        json!(["a", 2])
    );
    assert_eq!(serde_json::to_value(Empty).unwrap(), Value::Null);
    assert_eq!(
        serde_json::to_value(Empty::schema()).unwrap(),
        json!({"type":"null"})
    );
    assert_eq!(serde_json::to_value(EmptyTuple()).unwrap(), json!([]));
    let empty_tuple = serde_json::to_value(EmptyTuple::schema()).unwrap();
    assert_eq!(empty_tuple["type"], "array");
    assert_eq!(empty_tuple["maxItems"], 0);
    assert!(empty_tuple.get("prefixItems").is_none());
    let product = serde_json::to_value(Product::schema()).unwrap();
    assert_eq!(product["additionalProperties"], false);
    assert_eq!(product["properties"]["name"]["type"], "string");
}
