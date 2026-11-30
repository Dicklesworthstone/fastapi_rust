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

#[derive(JsonSchema, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
struct ConstrainedInput {
    #[validate(length(min = 2, max = 4))]
    display_name: String,
    #[validate(range(ge = 1, lt = 10))]
    quantity: u32,
    #[validate(range(gt = -1.0, le = 1.0), multiple_of = 0.1)]
    score: Option<f64>,
    #[validate(regex = "^[A-Z][A-Z][0-9]+$")]
    code: String,
    #[validate(email)]
    contact: Option<String>,
    #[validate(length(min = 1, max = 2))]
    tags: Vec<String>,
}

#[post("/constraints")]
async fn constrained_input(input: Valid<Json<ConstrainedInput>>) -> Json<ConstrainedInput> {
    input.0
}

#[derive(JsonSchema, Serialize, Deserialize, Validate)]
struct ConstrainedQuery {
    #[validate(range(ge = 1, le = 10))]
    limit: Option<u32>,
    #[validate(length(min = 2, max = 3))]
    label: Option<String>,
}

#[get("/constraint-query")]
async fn constrained_query(input: Valid<Query<ConstrainedQuery>>) -> Json<ConstrainedQuery> {
    Json(input.0.0)
}

fn constrained_client() -> TestClient<App> {
    TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(constrained_input_route())
            .route_entry(constrained_query_route())
            .build(),
    )
}

#[test]
fn served_validation_constraints_match_request_behavior_and_response_models() {
    let client = constrained_client();
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let operation = &spec["paths"]["/constraints"]["post"];
    let reference = json!({"$ref":"#/components/schemas/ConstrainedInput"});
    assert_eq!(
        operation["requestBody"]["content"]["application/json"]["schema"],
        reference
    );
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"],
        reference
    );
    let fields = &spec["components"]["schemas"]["ConstrainedInput"]["properties"];
    assert_eq!(fields["displayName"]["type"], "string");
    assert_eq!(fields["displayName"]["minLength"], 2);
    assert_eq!(fields["displayName"]["maxLength"], 4);
    assert_eq!(fields["quantity"]["minimum"], 1.0);
    assert_eq!(fields["quantity"]["exclusiveMaximum"], 10.0);
    assert_eq!(fields["score"]["anyOf"][0]["exclusiveMinimum"], -1.0);
    assert_eq!(fields["score"]["anyOf"][0]["maximum"], 1.0);
    assert_eq!(fields["score"]["anyOf"][0]["multipleOf"], 0.1);
    assert_eq!(fields["score"]["anyOf"][1], json!({"type":"null"}));
    assert_eq!(fields["contact"]["anyOf"][0]["format"], "email");
    assert_eq!(fields["code"]["pattern"], r"^[A-Z][A-Z][0-9]+(?![\s\S])");
    assert_eq!(fields["tags"]["minItems"], 1);
    assert_eq!(fields["tags"]["maxItems"], 2);

    let valid = json!({
        "displayName":"é🚀", "quantity":1, "score":1.0,
        "code":"AB123", "contact":"a@example.com", "tags":["one"]
    });
    let response = client.post("/constraints").json(&valid).send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().unwrap(), valid);

    for (field, invalid) in [
        ("displayName", json!("é")),
        ("displayName", json!("é🚀abc")),
        ("quantity", json!(0)),
        ("quantity", json!(10)),
        ("score", json!(-1.0)),
        ("score", json!(1.1)),
        ("score", json!(0.31)),
        ("code", json!("AB123\n")),
        ("contact", json!("invalid")),
        ("tags", json!([])),
        ("tags", json!(["one", "two", "three"])),
    ] {
        let mut body = valid.clone();
        body[field] = invalid;
        let response = client.post("/constraints").json(&body).send();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}"
        );
        let error: Value = response.json().unwrap();
        assert_eq!(error["detail"][0]["loc"], json!(["body", field]));
    }
    let mut edge = valid;
    edge["displayName"] = json!("é🚀ab");
    edge["quantity"] = json!(9);
    edge["score"] = Value::Null;
    edge["contact"] = Value::Null;
    edge["tags"] = json!(["one", "two"]);
    assert_eq!(
        client.post("/constraints").json(&edge).send().status(),
        StatusCode::OK
    );
}

#[test]
fn optional_query_constraints_survive_null_removal_and_serde_field_metadata() {
    let client = constrained_client();
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let parameters = spec["paths"]["/constraint-query"]["get"]["parameters"]
        .as_array()
        .unwrap();
    let limit = parameters.iter().find(|p| p["name"] == "limit").unwrap();
    assert_eq!(limit["required"], false);
    assert_eq!(limit["schema"]["type"], "integer");
    assert_eq!(limit["schema"]["minimum"], 1.0);
    assert_eq!(limit["schema"]["maximum"], 10.0);
    assert!(limit["schema"].get("anyOf").is_none());
    let label = parameters.iter().find(|p| p["name"] == "label").unwrap();
    assert_eq!(label["schema"]["minLength"], 2);
    assert_eq!(label["schema"]["maxLength"], 3);

    assert_eq!(
        client.get("/constraint-query").send().status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .get("/constraint-query?limit=10&label=%C3%A9%F0%9F%9A%80")
            .send()
            .status(),
        StatusCode::OK
    );
    for url in [
        "/constraint-query?limit=11",
        "/constraint-query?label=%C3%A9",
    ] {
        assert_eq!(
            client.get(url).send().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[derive(JsonSchema, Serialize, Deserialize, Validate)]
struct LengthBound<T> {
    #[validate(length(min = 2, max = 3))]
    value: T,
}

type DisplayName = String;

#[post("/length-text")]
async fn length_text(
    input: Valid<Json<LengthBound<DisplayName>>>,
) -> Json<LengthBound<DisplayName>> {
    input.0
}

#[post("/length-list")]
async fn length_list(input: Valid<Json<LengthBound<Vec<u32>>>>) -> Json<LengthBound<Vec<u32>>> {
    input.0
}

#[test]
fn generic_length_validators_use_the_concrete_schema_and_runtime_units() {
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(length_text_route())
            .route_entry(length_list_route())
            .build(),
    );
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    for (route, schema_type, min_key, max_key, valid, invalid) in [
        (
            "/length-text",
            "string",
            "minLength",
            "maxLength",
            json!("é🚀"),
            json!("é"),
        ),
        (
            "/length-list",
            "array",
            "minItems",
            "maxItems",
            json!([1, 2, 3]),
            json!([1]),
        ),
    ] {
        let field = &spec["paths"][route]["post"]["requestBody"]["content"]["application/json"]["schema"]
            ["properties"]["value"];
        assert_eq!(field["type"], schema_type);
        assert_eq!(field[min_key], 2);
        assert_eq!(field[max_key], 3);
        assert_eq!(
            client
                .post(route)
                .json(&json!({"value":valid}))
                .send()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            client
                .post(route)
                .json(&json!({"value":invalid}))
                .send()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[derive(JsonSchema)]
#[allow(dead_code)]
struct FormatAndPatternMetadata {
    #[schema(format = "custom-integer")]
    id: u64,
    #[schema(format = "email")]
    contact: Option<String>,
    #[validate(regex = "(one|two)+")]
    runtime_pattern: String,
}

#[test]
fn schema_hints_preserve_types_and_do_not_claim_untranslated_regex_semantics() {
    use fastapi_openapi::JsonSchema as _;
    let schema = serde_json::to_value(FormatAndPatternMetadata::schema()).unwrap();
    let fields = &schema["properties"];
    assert_eq!(fields["id"]["type"], "integer");
    assert_eq!(fields["id"]["format"], "custom-integer");
    assert_eq!(fields["contact"]["anyOf"][0]["format"], "email");
    assert_eq!(fields["contact"]["anyOf"][1], json!({"type":"null"}));
    assert_eq!(
        fields["runtime_pattern"]["x-validation-pattern"],
        "(one|two)+"
    );
    assert!(fields["runtime_pattern"].get("pattern").is_none());
}

#[derive(Default, JsonSchema, Serialize, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
struct FlatIdentity {
    #[validate(range(ge = 1))]
    user_id: u64,
    #[validate(length(min = 2, max = 30))]
    display_name: String,
    email: Option<String>,
    #[serde(default)]
    active: bool,
}

#[derive(Default, JsonSchema, Serialize, Deserialize, Validate)]
struct FlatOwner {
    label: String,
    #[serde(flatten)]
    #[validate(nested)]
    identity: FlatIdentity,
}

#[derive(Default, JsonSchema, Serialize, Deserialize, Validate)]
#[serde(default)]
struct FlatRecord {
    #[serde(alias = "v")]
    #[validate(range(le = 5))]
    version: u32,
    #[serde(flatten, default)]
    #[validate(nested)]
    owner: FlatOwner,
}

#[derive(JsonSchema, Serialize, Deserialize)]
struct FlatMap {
    name: String,
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, u32>,
}

#[derive(JsonSchema, Serialize, Deserialize)]
struct FlatPagination {
    total: u64,
    cursor: Option<String>,
}

#[derive(JsonSchema, Serialize, Deserialize)]
struct FlatPage<T> {
    items: Vec<T>,
    #[serde(flatten)]
    pagination: FlatPagination,
}

#[derive(JsonSchema, Serialize, Deserialize)]
struct CombinedFields {
    #[serde(flatten)]
    identity: FlatIdentity,
    #[serde(flatten)]
    pagination: FlatPagination,
}

#[derive(JsonSchema, Serialize, Deserialize, Validate)]
#[serde(transparent)]
struct TransparentDisplayName {
    #[validate(length(min = 2, max = 20))]
    value: String,
}

#[derive(JsonSchema, Serialize, Deserialize)]
#[serde(transparent)]
struct Transparent<T> {
    value: T,
    #[serde(skip)]
    marker: std::marker::PhantomData<()>,
}

#[post("/flat-records")]
async fn flat_records(_cx: &Cx, body: Valid<Json<FlatRecord>>) -> Json<FlatRecord> {
    body.0
}

#[post("/flat-maps")]
async fn flat_maps(_cx: &Cx, body: Json<FlatMap>) -> Json<FlatMap> {
    body
}

#[post("/flat-count-pages")]
async fn flat_count_pages(_cx: &Cx, body: Json<FlatPage<u32>>) -> Json<FlatPage<u32>> {
    body
}

#[post("/flat-name-pages")]
async fn flat_name_pages(_cx: &Cx, body: Json<FlatPage<String>>) -> Json<FlatPage<String>> {
    body
}

#[post("/display-names")]
async fn display_names(
    _cx: &Cx,
    body: Valid<Json<TransparentDisplayName>>,
) -> Json<TransparentDisplayName> {
    body.0
}

fn composition_client() -> TestClient<App> {
    TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(flat_records_route())
            .route_entry(flat_maps_route())
            .route_entry(flat_count_pages_route())
            .route_entry(flat_name_pages_route())
            .route_entry(display_names_route())
            .build(),
    )
}

#[test]
fn flattened_objects_publish_the_actual_wire_fields_and_keep_inner_requirements() {
    let client = composition_client();
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let operation = &spec["paths"]["/flat-records"]["post"];
    let reference = json!({"$ref": "#/components/schemas/FlatRecord"});
    assert_eq!(
        operation["requestBody"]["content"]["application/json"]["schema"],
        reference
    );
    assert_eq!(
        operation["responses"]["200"]["content"]["application/json"]["schema"],
        reference
    );
    let schema = &spec["components"]["schemas"]["FlatRecord"];
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["userId"]["type"], "integer");
    assert_eq!(schema["properties"]["userId"]["minimum"], 1.0);
    assert_eq!(schema["properties"]["displayName"]["type"], "string");
    assert_eq!(schema["properties"]["displayName"]["minLength"], 2);
    assert_eq!(schema["properties"]["version"]["maximum"], 5.0);
    assert_eq!(schema["properties"]["label"]["type"], "string");
    assert!(schema["properties"].get("owner").is_none());
    assert!(schema["properties"].get("identity").is_none());
    let required = schema["required"].as_array().unwrap();
    for field in ["label", "userId", "displayName"] {
        assert!(required.contains(&json!(field)));
    }
    for field in ["version", "email", "active"] {
        assert!(!required.contains(&json!(field)));
    }

    let body = json!({
        "version": 2,
        "label": "owner",
        "userId": 7,
        "displayName": "Ada",
        "email": null,
        "active": true
    });
    let response = client.post("/flat-records").json(&body).send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().unwrap(), body);

    // Serde applies ordinary field defaults but still deserializes the
    // flattened field's collected keys, even with #[serde(default)] on it.
    let defaults = client
        .post("/flat-records")
        .json(&json!({"label": "owner", "userId": 7, "displayName": "Ada"}))
        .send();
    assert_eq!(defaults.status(), StatusCode::OK);
    let defaults: Value = defaults.json().unwrap();
    assert_eq!(defaults["version"], 0);
    assert_eq!(defaults["active"], false);
    assert!(defaults["email"].is_null());
    let aliased = client
        .post("/flat-records")
        .json(&json!({"v": 4, "label": "owner", "userId": 7, "displayName": "Ada"}))
        .send();
    assert_eq!(aliased.status(), StatusCode::OK);
    assert_eq!(aliased.json::<Value>().unwrap()["version"], 4);
    for invalid in [
        json!({"label": "owner", "displayName": "Ada"}),
        json!({"label": "owner", "userId": "invalid", "displayName": "Ada"}),
        json!({"owner": {"label": "owner", "identity": {"userId": 7, "displayName": "Ada"}}}),
        json!({"version": 6, "label": "owner", "userId": 7, "displayName": "Ada"}),
        json!({"label": "owner", "userId": 0, "displayName": "Ada"}),
        json!({"label": "owner", "userId": 7, "displayName": "A"}),
    ] {
        assert_eq!(
            client.post("/flat-records").json(&invalid).send().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}

#[test]
fn flattened_map_uses_additional_properties_and_enforces_value_types() {
    let client = composition_client();
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let schema = &spec["components"]["schemas"]["FlatMap"];
    assert_eq!(schema["additionalProperties"]["type"], "integer");
    assert_eq!(schema["required"], json!(["name"]));
    assert!(schema["properties"].get("extra").is_none());
    for body in [
        json!({"name": "counters"}),
        json!({"name": "counters", "accepted": 3, "rejected": 1}),
    ] {
        let response = client.post("/flat-maps").json(&body).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().unwrap(), body);
    }
    assert_eq!(
        client
            .post("/flat-maps")
            .json(&json!({"name": "counters", "accepted": "invalid"}))
            .send()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[test]
fn generic_flattened_pages_keep_separate_item_schemas() {
    let client = composition_client();
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    for (path, kind, items) in [
        ("/flat-count-pages", "integer", json!([1, 2])),
        ("/flat-name-pages", "string", json!(["a", "b"])),
    ] {
        let operation = &spec["paths"][path]["post"];
        let schema = &operation["requestBody"]["content"]["application/json"]["schema"];
        assert_eq!(schema["properties"]["items"]["items"]["type"], kind);
        assert_eq!(schema["properties"]["total"]["type"], "integer");
        assert!(schema["properties"].get("pagination").is_none());
        assert_eq!(schema["required"], json!(["items", "total"]));
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"],
            *schema
        );
        let body = json!({"items": items, "total": 2, "cursor": null});
        let response = client.post(path).json(&body).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().unwrap(), body);
    }
}

#[test]
fn multiple_flattened_objects_preserve_disjoint_fields() {
    use fastapi_openapi::JsonSchema as _;
    let body = json!({
        "userId": 7, "displayName": "Ada", "email": null, "active": false,
        "total": 3, "cursor": null
    });
    let model: CombinedFields = serde_json::from_value(body.clone()).unwrap();
    assert_eq!(serde_json::to_value(model).unwrap(), body);
    let schema = serde_json::to_value(CombinedFields::schema()).unwrap();
    assert_eq!(schema["properties"]["userId"]["type"], "integer");
    assert_eq!(schema["properties"]["total"]["type"], "integer");
    assert_eq!(
        schema["required"],
        json!(["userId", "displayName", "total"])
    );
    assert!(schema["properties"].get("identity").is_none());
    assert!(schema["properties"].get("pagination").is_none());
}

#[test]
fn transparent_named_structs_publish_and_accept_their_inner_wire_type() {
    use fastapi_openapi::JsonSchema as _;
    let client = composition_client();
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let schema = &spec["components"]["schemas"]["TransparentDisplayName"];
    assert_eq!(schema["type"], "string");
    assert_eq!(schema["minLength"], 2);
    assert_eq!(schema["maxLength"], 20);
    let operation = &spec["paths"]["/display-names"]["post"];
    assert_eq!(
        operation["requestBody"]["content"]["application/json"]["schema"],
        json!({"$ref": "#/components/schemas/TransparentDisplayName"})
    );
    let response = client.post("/display-names").json(&json!("Ada")).send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.json::<Value>().unwrap(), json!("Ada"));
    for invalid in [json!({"value": "Ada"}), json!("A")] {
        assert_eq!(
            client.post("/display-names").json(&invalid).send().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    let tuple: Transparent<(u32, bool)> = serde_json::from_value(json!([3, true])).unwrap();
    assert_eq!(serde_json::to_value(tuple).unwrap(), json!([3, true]));
    let schema = serde_json::to_value(Transparent::<(u32, bool)>::schema()).unwrap();
    assert_eq!(schema["type"], "array");
    assert_eq!(schema["prefixItems"][0]["type"], "integer");
    assert_eq!(schema["prefixItems"][1]["type"], "boolean");
    assert_eq!(schema["maxItems"], 2);
}

mod recursive_models {
    use super::*;
    use fastapi_openapi::JsonSchema as _;
    use fastapi_rust::{OpenApiConfig, OpenApiExt};

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct Tree<T> {
        value: T,
        #[serde(default)]
        children: Vec<Tree<T>>,
        next: Option<Box<Tree<T>>>,
    }

    #[post("/recursive-counts")]
    async fn counts(body: Json<Tree<u32>>) -> Json<Tree<u32>> {
        body
    }

    #[post("/recursive-labels")]
    async fn labels(body: Json<Tree<String>>) -> Json<Tree<String>> {
        body
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct Left {
        name: String,
        #[serde(default)]
        children: Vec<Left>,
        right: Option<Box<Right>>,
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct Right {
        enabled: bool,
        left: Option<Box<Left>>,
    }

    #[post("/recursive-left")]
    async fn left(body: Json<Left>) -> Json<Left> {
        body
    }

    #[post("/recursive-right")]
    async fn right(body: Json<Right>) -> Json<Right> {
        body
    }

    fn assert_references(document: &Value, value: &Value) {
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
                    assert_references(document, value);
                }
            }
            Value::Array(values) => {
                for value in values {
                    assert_references(document, value);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn recursive_generic_bodies_round_trip_and_export_distinct_resolving_schemas() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(counts_route())
            .route_entry(labels_route())
            .build();
        let exported = serde_json::to_value(app.openapi()).unwrap();
        let client = TestClient::new(app);
        let served: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(served, exported);
        assert_references(&served, &served);
        let counts = &served["paths"]["/recursive-counts"]["post"];
        let labels = &served["paths"]["/recursive-labels"]["post"];
        let count_schema = &counts["requestBody"]["content"]["application/json"]["schema"];
        let label_schema = &labels["requestBody"]["content"]["application/json"]["schema"];
        assert_eq!(count_schema["properties"]["value"]["type"], "integer");
        assert_eq!(label_schema["properties"]["value"]["type"], "string");
        let count_reference = count_schema["properties"]["children"]["items"]["$ref"]
            .as_str()
            .unwrap();
        let label_reference = label_schema["properties"]["children"]["items"]["$ref"]
            .as_str()
            .unwrap();
        assert_ne!(count_reference, label_reference);
        assert_eq!(
            served.pointer(&count_reference[1..]).unwrap()["properties"]["value"]["type"],
            "integer"
        );
        assert_eq!(
            served.pointer(&label_reference[1..]).unwrap()["properties"]["value"]["type"],
            "string"
        );
        assert_eq!(
            counts["responses"]["200"]["content"]["application/json"]["schema"],
            *count_schema
        );
        for (path, body) in [
            (
                "/recursive-counts",
                json!({"value":1,"children":[{"value":2,"children":[],"next":null}],"next":{"value":3,"children":[],"next":null}}),
            ),
            (
                "/recursive-labels",
                json!({"value":"root","children":[{"value":"leaf","children":[],"next":null}],"next":null}),
            ),
        ] {
            let response = client.post(path).json(&body).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().unwrap(), body);
        }
        assert_eq!(
            client
                .post("/recursive-counts")
                .json(&json!({"value":1,"children":[{"value":"invalid"}]}))
                .send()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    fn mutual_app(reverse: bool) -> App {
        let builder = App::builder().openapi(OpenApiConfig::new());
        if reverse {
            builder
                .route_entry(right_route())
                .route_entry(left_route())
                .build()
        } else {
            builder
                .route_entry(left_route())
                .route_entry(right_route())
                .build()
        }
    }

    #[test]
    fn mutually_recursive_definitions_are_independent_of_registration_order() {
        let first = mutual_app(false);
        let second = mutual_app(true);
        let first_document = serde_json::to_value(first.openapi()).unwrap();
        let second_document = serde_json::to_value(second.openapi()).unwrap();
        assert_eq!(first_document, second_document);
        assert_references(&first_document, &first_document);
        assert_eq!(
            first_document["components"]["schemas"]["Left"]["type"],
            "object"
        );
        assert_eq!(
            first_document["components"]["schemas"]["Right"]["type"],
            "object"
        );
        let client = TestClient::new(first);
        let body = json!({
            "name":"parent",
            "children":[],
            "right":{"enabled":true,"left":{"name":"child","children":[],"right":null}}
        });
        let response = client.post("/recursive-left").json(&body).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().unwrap(), body);
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct GenericLeft<T> {
        value: T,
        right: Option<Box<GenericRight<T>>>,
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct GenericRight<T> {
        left: Option<Box<GenericLeft<T>>>,
    }

    #[test]
    fn direct_recursive_and_indirect_generic_schemas_are_self_contained() {
        let integer = serde_json::to_value(GenericLeft::<u32>::schema()).unwrap();
        let text = serde_json::to_value(GenericLeft::<String>::schema()).unwrap();
        assert_eq!(integer["properties"]["value"]["type"], "integer");
        assert_eq!(text["properties"]["value"]["type"], "string");
        let integer_names = integer["$defs"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>();
        let text_names = text["$defs"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>();
        assert!(integer_names.iter().all(|name| !text_names.contains(name)));
        for document in [
            integer,
            text,
            serde_json::to_value(Left::schema()).unwrap(),
            serde_json::to_value(Right::schema()).unwrap(),
            serde_json::to_value(<Option<Vec<Box<Tree<u32>>>>>::schema()).unwrap(),
        ] {
            assert!(document["$defs"].is_object());
            assert_references(&document, &document);
            let decoded: fastapi_openapi::Schema =
                serde_json::from_value(document.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), document);
        }
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Expression {
        Literal { value: i64 },
        Sum { items: Vec<Expression> },
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(transparent)]
    struct NestedLists(Vec<NestedLists>);

    #[post("/recursive-expression")]
    async fn expression(body: Json<Expression>) -> Json<Expression> {
        body
    }

    #[post("/recursive-lists")]
    async fn lists(body: Json<NestedLists>) -> Json<NestedLists> {
        body
    }

    #[test]
    fn recursive_enum_fields_and_transparent_models_match_the_wire_shape() {
        let client = TestClient::new(
            App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(expression_route())
                .route_entry(lists_route())
                .build(),
        );
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        assert_references(&spec, &spec);
        assert_eq!(
            spec["components"]["schemas"]["NestedLists"]["type"],
            "array"
        );
        assert!(spec["components"]["schemas"]["Expression"]["oneOf"].is_array());
        for (path, body) in [
            (
                "/recursive-expression",
                json!({"kind":"sum","items":[{"kind":"literal","value":7},{"kind":"sum","items":[]}]}),
            ),
            ("/recursive-lists", json!([[[]], []])),
        ] {
            let response = client.post(path).json(&body).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().unwrap(), body);
        }
        assert_eq!(
            client
                .post("/recursive-lists")
                .json(&json!({}))
                .send()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct RecursiveFlatten {
        #[serde(flatten)]
        inner: Box<RecursiveFlatten>,
    }

    #[test]
    #[should_panic(expected = "recursive flattened fields")]
    fn recursive_flattening_is_rejected_before_publishing_a_contract() {
        let _ = RecursiveFlatten::schema();
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(tag = "kind")]
    enum InternalNewtype {
        Branch(ClosedBranch),
        Leaf,
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ClosedBranch {
        child: Option<Box<InternalNewtype>>,
    }

    #[test]
    fn recursive_internal_newtype_ref_does_not_publish_a_contradictory_closed_schema() {
        let body = json!({"child":{"kind":"Branch","child":{"kind":"Leaf"}}});
        let decoded: ClosedBranch = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), body);
        let error = std::panic::catch_unwind(ClosedBranch::schema)
            .expect_err("a closed recursive reference cannot acquire a tag through allOf");
        let message = error
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| error.downcast_ref::<&str>().copied())
            .unwrap();
        assert!(message.contains("internally tagged recursive newtype payloads"));
    }
}

mod custom_codecs {
    use super::*;
    use fastapi_rust::OpenApiConfig;

    // The domain type deliberately has no serde or JsonSchema implementation.
    struct DatabaseId(u32);

    mod decimal_string {
        use super::DatabaseId;
        use serde::{Deserialize, Deserializer, Serializer, de::Error};

        pub fn serialize<S: Serializer>(id: &DatabaseId, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(&id.0.to_string())
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<DatabaseId, D::Error> {
            String::deserialize(deserializer)?
                .parse()
                .map(DatabaseId)
                .map_err(D::Error::custom)
        }
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct ItemWithCodec {
        #[serde(with = "decimal_string")]
        #[schema(value_type = String)]
        id: DatabaseId,
        event: Event,
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(tag = "kind", content = "value")]
    enum Event {
        Lookup(
            #[serde(with = "decimal_string")]
            #[schema(value_type = String)]
            DatabaseId,
        ),
    }

    #[post("/codec-items")]
    async fn codec_items(body: Json<ItemWithCodec>) -> Json<ItemWithCodec> {
        body
    }

    #[test]
    fn served_codec_schemas_and_round_trip_match_the_wire_values() {
        let client = TestClient::new(
            App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(codec_items_route())
                .build(),
        );
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let op = &spec["paths"]["/codec-items"]["post"];
        let model = &op["requestBody"]["content"]["application/json"]["schema"];
        assert_eq!(
            op["responses"]["200"]["content"]["application/json"]["schema"],
            *model
        );
        let object = spec
            .pointer(model["$ref"].as_str().unwrap().trim_start_matches('#'))
            .unwrap();
        let properties = &object["properties"];
        assert_eq!(properties["id"]["type"], "string");
        assert_eq!(
            properties["event"]["oneOf"][0]["properties"]["value"]["type"],
            "string"
        );

        let body = json!({"id":"1234","event":{"kind":"Lookup","value":"42"}});
        let response = client.post("/codec-items").json(&body).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().unwrap(), body);
        let invalid = json!({"id":1234,"event":{"kind":"Lookup","value":"42"}});
        assert_eq!(
            client.post("/codec-items").json(&invalid).send().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}
