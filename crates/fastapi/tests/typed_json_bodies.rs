//! JSON extractor types determine shared-body behavior independently of spelling.
#![allow(clippy::unused_async, clippy::unnecessary_wraps)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{Json as Payload, JsonExtractError, OpenApiConfig, ValidExtractError};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

type BodyOf<T> = Payload<T>;
type OptionalBody<T> = Option<BodyOf<T>>;
type CheckedBody<T> = Valid<BodyOf<T>>;
type OptionalChecked<T> = Option<CheckedBody<T>>;

#[derive(Clone, Deserialize, JsonSchema, Validate)]
struct Item {
    #[validate(length(min = 3))]
    name: String,
}

fn summary(item: Item, count: u128, note: Option<String>) -> String {
    format!("{}:{count}:{}", item.name, note.unwrap_or_default())
}

#[post("/mixed")]
async fn mixed(item: BodyOf<Item>, count: Json<u128>, note: OptionalBody<String>) -> Json<String> {
    Json(summary(item.0, count.0, note.map(|value| value.0)))
}

#[post("/aliases")]
async fn aliases(
    item: BodyOf<Item>,
    count: BodyOf<u128>,
    note: OptionalBody<String>,
) -> Json<String> {
    Json(summary(item.0, count.0, note.map(|value| value.0)))
}

#[post("/renamed")]
async fn renamed(
    Payload(item): Payload<Item>,
    Payload(count): Payload<u128>,
    note: Option<Payload<String>>,
) -> Json<String> {
    Json(summary(item, count, note.map(|value| value.0)))
}

#[post("/optional")]
async fn optional(
    item: OptionalChecked<Item>,
    note: OptionalBody<String>,
) -> Json<(Option<String>, Option<String>)> {
    Json((item.map(|value| value.0.0.name), note.map(|value| value.0)))
}

#[post("/checked")]
async fn checked(
    item: CheckedBody<Item>,
    count: BodyOf<u32>,
    #[query] version: u32,
) -> Json<String> {
    Json(format!("{}:{}:{version}", item.0.0.name, count.0))
}

#[post("/pair")]
async fn pair(item: CheckedBody<Item>, count: BodyOf<u32>) -> Json<String> {
    Json(format!("{}:{}", item.0.0.name, count.0))
}

#[post("/embedded")]
async fn embedded(#[body(embed, alias = "record")] item: BodyOf<Item>) -> Json<String> {
    Json(item.0.name)
}

#[post("/optional-model")]
async fn optional_model(
    #[body(embed, alias = "record")] item: Option<Item>,
) -> Json<Option<String>> {
    Json(item.map(|value| value.name))
}

#[post("/whole")]
async fn whole(item: CheckedBody<Item>) -> Json<String> {
    Json(item.0.0.name)
}

#[post("/whole-number")]
async fn whole_number(count: BodyOf<u128>) -> Json<String> {
    Json(count.0.to_string())
}

#[post("/whole-optional")]
async fn whole_optional(item: OptionalBody<Item>) -> Json<Option<String>> {
    Json(item.map(|value| value.0.name))
}

fn body_app() -> App {
    App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(mixed_route())
        .route_entry(aliases_route())
        .route_entry(renamed_route())
        .route_entry(optional_route())
        .route_entry(checked_route())
        .route_entry(pair_route())
        .route_entry(embedded_route())
        .route_entry(optional_model_route())
        .route_entry(whole_route())
        .route_entry(whole_number_route())
        .route_entry(whole_optional_route())
        .build()
}

fn schema<'a>(document: &'a Value, path: &str) -> &'a Value {
    &document["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]
}

fn field_contracts<'a>(schema: &'a Value, field: &str) -> Vec<&'a Value> {
    let mut found = Vec::new();
    if schema["properties"].get(field).is_some() {
        found.push(schema);
    }
    if let Some(members) = schema["allOf"].as_array() {
        for member in members {
            found.extend(field_contracts(member, field));
        }
    }
    found
}

#[test]
fn aliases_and_renamed_extractors_share_runtime_and_served_exported_contracts() {
    let app = body_app();
    let document: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    assert_eq!(
        document,
        serde_json::to_value(app.openapi_builder().build()).unwrap()
    );
    let expected = schema(&document, "/mixed");
    assert_eq!(expected["required"], json!(["item", "count"]));
    assert_eq!(expected["properties"]["count"]["type"], "integer");
    assert!(
        expected["properties"]["note"]["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .any(|part| part["type"] == "null")
    );
    for path in ["/aliases", "/renamed"] {
        assert_eq!(schema(&document, path), expected, "{path}");
    }
    let client = TestClient::new(app);
    assert_eq!(
        client.get("/openapi.json").send().json::<Value>().unwrap(),
        document
    );
    for path in ["/mixed", "/aliases", "/renamed"] {
        let response = client
            .post(path)
            .json(&json!({"item":{"name":"typed"},"count":7,"note":"ok"}))
            .send();
        assert_eq!(response.status_code(), 200, "{path}");
        assert_eq!(response.json::<String>().unwrap(), "typed:7:ok");
        let missing = client
            .post(path)
            .json(&json!({"item":{"name":"typed"}}))
            .send();
        assert_eq!(missing.status_code(), 422);
        assert_eq!(
            missing.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["body", "count"])
        );
    }
}

#[test]
fn optional_and_validated_aliases_preserve_absence_null_and_nested_locations() {
    let client = TestClient::new(body_app());
    let absent = client.post("/optional").send();
    assert_eq!(absent.status_code(), 200);
    assert_eq!(absent.json::<Value>().unwrap(), json!([null, null]));
    for value in [json!({}), json!({"item":null,"note":null})] {
        assert_eq!(
            client
                .post("/optional")
                .json(&value)
                .send()
                .json::<Value>()
                .unwrap(),
            json!([null, null])
        );
    }
    let supplied = client
        .post("/optional")
        .json(&json!({"item":{"name":"valid"},"note":"text"}))
        .send();
    assert_eq!(supplied.json::<Value>().unwrap(), json!(["valid", "text"]));
    let invalid = client
        .post("/optional")
        .json(&json!({"item":{"name":"x"},"note":42}))
        .send();
    assert_eq!(invalid.status_code(), 422);
    let errors = invalid.json::<Value>().unwrap();
    let locations: Vec<_> = errors["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["loc"].clone())
        .collect();
    assert_eq!(
        locations,
        [json!(["body", "item", "name"]), json!(["body", "note"])]
    );
    let required = client
        .post("/aliases")
        .json(&json!({"item":null,"count":null}))
        .send();
    assert_eq!(required.status_code(), 422);
    let document: Value = client.get("/openapi.json").send().json().unwrap();
    assert_ne!(
        document["paths"]["/optional"]["post"]["requestBody"]["required"],
        true
    );
    assert!(
        schema(&document, "/optional")["required"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
}

#[test]
fn embedding_is_explicit_for_single_aliases_and_bare_optional_models() {
    let client = TestClient::new(body_app());
    for path in ["/embedded", "/optional-model"] {
        let supplied = client
            .post(path)
            .json(&json!({"record":{"name":"nested"}}))
            .send();
        assert_eq!(supplied.status_code(), 200);
        assert_eq!(supplied.json::<Value>().unwrap(), json!("nested"));
    }
    for body in [json!({}), json!({"record":null})] {
        assert_eq!(
            client
                .post("/optional-model")
                .json(&body)
                .send()
                .json::<Value>()
                .unwrap(),
            Value::Null
        );
    }
    assert_eq!(
        client
            .post("/embedded")
            .json(&json!({"name":"unwrapped"}))
            .send()
            .status_code(),
        422
    );
    assert_eq!(
        client
            .post("/whole")
            .json(&json!({"name":"unwrapped"}))
            .send()
            .json::<String>()
            .unwrap(),
        "unwrapped"
    );
    assert_eq!(
        client
            .post("/whole")
            .json(&json!({"item":{"name":"nested"}}))
            .send()
            .status_code(),
        422
    );
    for optional in [
        client.post("/whole-optional").send(),
        client.post("/whole-optional").json(&Value::Null).send(),
    ] {
        assert_eq!(optional.status_code(), 200);
        assert_eq!(optional.json::<Value>().unwrap(), Value::Null);
    }
    let number = client
        .post("/whole-number")
        .header("content-type", "application/json")
        .body_str(u128::MAX.to_string())
        .send();
    assert_eq!(number.json::<String>().unwrap(), u128::MAX.to_string());
    let document: Value = client.get("/openapi.json").send().json().unwrap();
    assert_eq!(
        schema(&document, "/embedded")["required"],
        json!(["record"])
    );
    assert!(
        schema(&document, "/optional-model")["required"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    assert!(schema(&document, "/whole")["$ref"].is_string());
    assert!(schema(&document, "/whole").get("properties").is_none());
}

#[test]
fn shared_alias_errors_aggregate_and_exact_handlers_keep_whole_body_compatibility() {
    let normal = TestClient::new(body_app());
    let response = normal
        .post("/checked?version=bad")
        .json(&json!({"item":{"name":"x"},"count":"bad"}))
        .send();
    assert_eq!(response.status_code(), 422);
    let errors = response.json::<Value>().unwrap();
    let locations: Vec<_> = errors["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["loc"].clone())
        .collect();
    assert_eq!(
        locations,
        [
            json!(["body", "item", "name"]),
            json!(["body", "count"]),
            json!(["query", "version"])
        ]
    );

    let client = TestClient::new(
        App::builder()
            .route_entry(pair_route())
            .route_entry(whole_route())
            .exception_handler::<ValidationErrors, _>(|_, _| {
                Response::with_status(StatusCode::CONFLICT).body_text("fields")
            })
            .exception_handler::<JsonExtractError, _>(|_, _| {
                Response::with_status(StatusCode::BAD_REQUEST).body_text("read")
            })
            .exception_handler::<ValidExtractError<JsonExtractError>, _>(|_, _| {
                Response::with_status(StatusCode::FORBIDDEN).body_text("outer")
            })
            .build(),
    );
    for (path, body, status, text) in [
        (
            "/pair",
            "{\"item\":{\"name\":\"x\"},\"count\":1}",
            409,
            "fields",
        ),
        ("/pair", "{", 400, "read"),
        ("/whole", "{\"name\":\"x\"}", 403, "outer"),
        ("/whole", "{", 403, "outer"),
    ] {
        let response = client
            .post(path)
            .header("content-type", "application/json")
            .body_str(body)
            .send();
        assert_eq!(response.status_code(), status, "{path}: {body}");
        assert_eq!(response.text(), text);
    }
}

#[derive(Debug)]
struct ProviderError(&'static str);

impl From<JsonExtractError> for ProviderError {
    fn from(_: JsonExtractError) -> Self {
        Self("read")
    }
}
impl From<ValidationErrors> for ProviderError {
    fn from(_: ValidationErrors) -> Self {
        Self("fields")
    }
}
impl From<ValidExtractError<JsonExtractError>> for ProviderError {
    fn from(_: ValidExtractError<JsonExtractError>) -> Self {
        Self("outer")
    }
}
impl IntoResponse for ProviderError {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::BAD_REQUEST).body_text(self.0)
    }
}

#[depends(provider = TypedProvider)]
fn typed_provider(item: CheckedBody<Item>, count: BodyOf<u128>) -> Result<String, ProviderError> {
    Ok(format!("{}:{}", item.0.0.name, count.0))
}

#[post("/provider")]
async fn provider(value: Depends<TypedProvider>) -> Json<String> {
    Json(value.into_inner().0)
}

#[post("/provider-first")]
async fn provider_first(
    value: Depends<TypedProvider>,
    item: BodyOf<Item>,
    count: BodyOf<u128>,
) -> Json<String> {
    Json(format!(
        "{}|{}:{}",
        value.into_inner().0,
        item.0.name,
        count.0
    ))
}

#[post("/provider-last")]
async fn provider_last(
    item: BodyOf<Item>,
    count: BodyOf<u128>,
    value: Depends<TypedProvider>,
) -> Json<String> {
    Json(format!(
        "{}|{}:{}",
        value.into_inner().0,
        item.0.name,
        count.0
    ))
}

#[depends(provider = OuterOnly)]
fn outer_only(
    left: CheckedBody<Item>,
    right: CheckedBody<Item>,
) -> Result<String, ValidExtractError<JsonExtractError>> {
    Ok(format!("{}:{}", left.0.0.name, right.0.0.name))
}

#[depends(provider = WholeChecked)]
fn whole_checked(item: CheckedBody<Item>) -> Result<String, ValidExtractError<JsonExtractError>> {
    Ok(item.0.0.name)
}

#[post("/outer-only")]
async fn outer_provider(value: Depends<OuterOnly>) -> Json<String> {
    Json(value.into_inner().0)
}

#[post("/whole-provider")]
async fn whole_provider(value: Depends<WholeChecked>) -> Json<String> {
    Json(value.into_inner().0)
}

fn provider_app() -> App {
    App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(provider_route())
        .route_entry(provider_first_route())
        .route_entry(provider_last_route())
        .route_entry(outer_provider_route())
        .route_entry(whole_provider_route())
        .build()
}

#[test]
fn provider_aliases_keep_direct_conversions_and_existing_outer_rejections() {
    let client = TestClient::new(provider_app());
    for (body, message) in [
        ("{", "read"),
        ("{}", "fields"),
        ("{\"item\":{\"name\":\"x\"},\"count\":1}", "fields"),
    ] {
        let response = client
            .post("/provider")
            .header("content-type", "application/json")
            .body_str(body)
            .send();
        assert_eq!(response.status_code(), 400);
        assert_eq!(response.text(), message);
    }
    let client = TestClient::new(
        App::builder()
            .route_entry(provider_route())
            .route_entry(outer_provider_route())
            .route_entry(whole_provider_route())
            .exception_handler::<ProviderError, _>(|_, error| {
                Response::with_status(StatusCode::CONFLICT).body_text(error.0)
            })
            .exception_handler::<ValidExtractError<JsonExtractError>, _>(|_, error| {
                let kind = match error {
                    ValidExtractError::Extract(_) => "extract",
                    ValidExtractError::Validation(_) => "validation",
                };
                Response::with_status(StatusCode::FORBIDDEN).body_text(kind)
            })
            .build(),
    );
    for (path, body, status, text) in [
        ("/provider", "{}", 409, "fields"),
        ("/outer-only", "{", 403, "extract"),
        (
            "/outer-only",
            "{\"left\":{\"name\":\"x\"},\"right\":{\"name\":\"valid\"}}",
            403,
            "validation",
        ),
        ("/whole-provider", "{\"name\":\"x\"}", 403, "validation"),
        ("/whole-provider", "{", 403, "extract"),
    ] {
        let response = client
            .post(path)
            .header("content-type", "application/json")
            .body_str(body)
            .send();
        assert_eq!(response.status_code(), status, "{path}");
        assert_eq!(response.text(), text);
    }
}

#[test]
fn exact_wide_numbers_share_one_stream_across_typed_provider_and_route_plans() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    for path in ["/provider-first", "/provider-last"] {
        let bytes = format!(
            "{{\"item\":{{\"name\":\"streamed\"}},\"count\":{}}}",
            u128::MAX
        );
        let reads = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&reads);
        let chunks = bytes
            .as_bytes()
            .chunks(7)
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>();
        let expected_reads = chunks.len();
        let stream = chunks
            .into_iter()
            .inspect(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
            })
            .map(Ok::<_, fastapi_core::RequestBodyStreamError>);
        let mut request = Request::new(Method::Post, path);
        request
            .headers_mut()
            .insert("content-type", b"application/json".to_vec());
        request.set_body(fastapi_core::Body::streaming(asupersync::stream::iter(
            stream,
        )));
        let app = provider_app();
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let response = match std::pin::pin!(app.handle(&ctx, &mut request))
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(response) => response,
            Poll::Pending => panic!("ready input should finish in one poll"),
        };
        assert_eq!(response.status(), StatusCode::OK);
        let fastapi_core::ResponseBody::Bytes(body) = response.into_parts().2 else {
            panic!("JSON bytes");
        };
        let expected = format!("streamed:{}|streamed:{}", u128::MAX, u128::MAX);
        assert_eq!(serde_json::from_slice::<String>(&body).unwrap(), expected);
        assert_eq!(reads.load(Ordering::SeqCst), expected_reads);
    }
}

#[derive(Debug)]
struct QueryOnlyError;
impl From<fastapi_rust::QueryExtractError> for QueryOnlyError {
    fn from(_: fastapi_rust::QueryExtractError) -> Self {
        Self
    }
}
impl IntoResponse for QueryOnlyError {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::BAD_REQUEST).body_text("query")
    }
}

#[depends(provider = QueryOnly)]
fn query_only(#[query] limit: u32) -> Result<u32, QueryOnlyError> {
    Ok(limit)
}

#[derive(Clone, Deserialize)]
struct Opaque {
    value: u32,
}

#[depends(provider = OpaqueEntry)]
fn opaque_entry<T>(#[body(embed, alias = "entry")] value: T) -> Result<T, ProviderError>
where
    T: serde::de::DeserializeOwned + Clone + Send + Sync + 'static,
{
    Ok(value)
}

#[post("/query-only")]
async fn query_endpoint(value: Depends<QueryOnly>) -> Json<u32> {
    Json(value.into_inner().0)
}

#[post("/opaque")]
async fn opaque_endpoint(value: Depends<OpaqueEntry<Opaque>>) -> Json<u32> {
    Json(value.into_inner().0.value)
}

#[test]
fn typed_planning_preserves_query_only_error_bounds_and_generic_schema_fallbacks() {
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(query_endpoint_route())
        .route_entry(opaque_endpoint_route())
        .build();
    let document: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    assert!(
        document["paths"]["/query-only"]["post"]
            .get("requestBody")
            .is_none()
    );
    let fields = field_contracts(schema(&document, "/opaque"), "entry");
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0]["properties"]["entry"], true);
    assert_eq!(fields[0]["required"], json!(["entry"]));
    let client = TestClient::new(app);
    assert_eq!(
        client
            .post("/query-only?limit=7")
            .send()
            .json::<u32>()
            .unwrap(),
        7
    );
    assert_eq!(client.post("/query-only?limit=bad").send().text(), "query");
    assert_eq!(
        client
            .post("/opaque")
            .json(&json!({"entry":{"value":11}}))
            .send()
            .json::<u32>()
            .unwrap(),
        11
    );
    assert_eq!(
        client.post("/opaque").json(&json!({})).send().text(),
        "fields"
    );
}

#[derive(Clone, Deserialize, JsonSchema, Validate)]
struct NestedOrder {
    #[serde(rename = "line_items", alias = "items")]
    items: Vec<NestedLine>,
}

#[derive(Clone, Deserialize, JsonSchema)]
struct NestedLine {
    #[serde(rename = "count", alias = "qty")]
    quantity: u32,
}

fn order_count(order: &NestedOrder) -> u32 {
    order.items.iter().map(|line| line.quantity).sum()
}

#[post("/nested-whole")]
async fn nested_whole(order: BodyOf<NestedOrder>) -> Json<u32> {
    Json(order_count(&order))
}

#[post("/nested-optional")]
async fn nested_optional(order: OptionalBody<NestedOrder>) -> Json<Option<u32>> {
    Json(order.as_ref().map(|order| order_count(order)))
}

#[post("/nested-embedded")]
async fn nested_embedded(
    #[body(embed, alias = "order")] order: CheckedBody<NestedOrder>,
) -> Json<u32> {
    Json(order_count(&order))
}

#[post("/nested-shared")]
async fn nested_shared(
    order: BodyOf<NestedOrder>,
    version: BodyOf<u32>,
    #[query] limit: u32,
) -> Json<(u32, u32, u32)> {
    Json((order_count(&order), version.0, limit))
}

#[depends(provider = NestedProvider)]
fn nested_provider(
    #[body(embed, alias = "order")] order: CheckedBody<NestedOrder>,
) -> Result<NestedOrder, ValidExtractError<JsonExtractError>> {
    Ok(order.0.0)
}

#[post("/nested-provider")]
async fn nested_provider_endpoint(order: Depends<NestedProvider>) -> Json<u32> {
    Json(order_count(&order.into_inner().0))
}

fn nested_app() -> App {
    App::builder()
        .route_entry(nested_whole_route())
        .route_entry(nested_optional_route())
        .route_entry(nested_embedded_route())
        .route_entry(nested_shared_route())
        .route_entry(nested_provider_endpoint_route())
        .build()
}

#[test]
fn nested_body_type_errors_keep_wire_aliases_and_array_indices() {
    let client = TestClient::new(nested_app());
    for (field, quantity) in [("line_items", "count"), ("items", "qty")] {
        let body = json!({(field): [{(quantity): 2}, {(quantity): "bad"}]});
        for path in ["/nested-whole", "/nested-optional"] {
            let response = client.post(path).json(&body).send();
            assert_eq!(response.status_code(), 422, "{path}");
            let errors = response.json::<Value>().unwrap();
            assert_eq!(errors["detail"].as_array().unwrap().len(), 1);
            assert_eq!(errors["detail"][0]["type"], "json_type");
            assert_eq!(
                errors["detail"][0]["loc"],
                json!(["body", field, 1, quantity]),
                "{path}"
            );
        }
        for path in ["/nested-embedded", "/nested-provider"] {
            let response = client.post(path).json(&json!({"order": body})).send();
            assert_eq!(response.status_code(), 422, "{path}");
            let errors = response.json::<Value>().unwrap();
            assert_eq!(errors["detail"][0]["type"], "json_type");
            assert_eq!(
                errors["detail"][0]["loc"],
                json!(["body", "order", field, 1, quantity]),
                "{path}"
            );
        }
    }
    for (path, body) in [
        ("/nested-whole", json!({"items": [{"qty": 2}]})),
        (
            "/nested-embedded",
            json!({"order": {"items": [{"qty": 2}]}}),
        ),
        (
            "/nested-provider",
            json!({"order": {"items": [{"qty": 2}]}}),
        ),
    ] {
        let response = client.post(path).json(&body).send();
        assert_eq!(response.status_code(), 200, "{path}");
        assert_eq!(response.json::<u32>().unwrap(), 2);
    }
    for response in [
        client.post("/nested-optional").send(),
        client.post("/nested-optional").json(&Value::Null).send(),
    ] {
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.json::<Value>().unwrap(), Value::Null);
    }
}

#[test]
fn nested_data_errors_aggregate_without_turning_syntax_into_field_errors() {
    let client = TestClient::new(nested_app());
    let response = client
        .post("/nested-shared?limit=bad")
        .json(&json!({"order": {"items": [{"qty": "bad"}]}, "version": "bad"}))
        .send();
    assert_eq!(response.status_code(), 422);
    let errors = response.json::<Value>().unwrap();
    let details = errors["detail"].as_array().unwrap();
    assert_eq!(details.len(), 3);
    assert_eq!(
        details[0]["loc"],
        json!(["body", "order", "items", 0, "qty"])
    );
    assert_eq!(details[0]["type"], "json_type");
    assert_eq!(details[1]["loc"], json!(["body", "version"]));
    assert_eq!(details[1]["type"], "json_type");
    assert_eq!(details[2]["loc"], json!(["query", "limit"]));

    for path in ["/nested-whole", "/nested-optional", "/nested-embedded"] {
        let response = client
            .post(path)
            .header("content-type", "application/json")
            .body_str("{")
            .send();
        assert_eq!(response.status_code(), 422, "{path}");
        let errors = response.json::<Value>().unwrap();
        assert_eq!(errors["detail"].as_array().unwrap().len(), 1);
        assert_eq!(errors["detail"][0]["type"], "json_invalid");
        assert_eq!(errors["detail"][0]["loc"], json!(["body"]));
    }
    let trailing = client
        .post("/nested-whole")
        .header("content-type", "application/json")
        .body_str("{\"items\":[]} true")
        .send();
    assert_eq!(trailing.status_code(), 422);
    assert_eq!(
        trailing.json::<Value>().unwrap()["detail"][0]["type"],
        "json_invalid"
    );
}

#[test]
fn nested_diagnostics_preserve_exact_json_and_valid_rejection_dispatch() {
    let client = TestClient::new(
        App::builder()
            .route_entry(nested_whole_route())
            .route_entry(nested_embedded_route())
            .route_entry(nested_provider_endpoint_route())
            .exception_handler::<ValidationErrors, _>(|_, _| {
                Response::with_status(StatusCode::CONFLICT).body_text("aggregate")
            })
            .exception_handler::<JsonExtractError, _>(|_, error| {
                let JsonExtractError::Validation(errors) = error else {
                    panic!("nested model data errors must retain their typed diagnostics");
                };
                assert_eq!(errors.errors[0].error_type, "json_type");
                Response::with_status(StatusCode::BAD_REQUEST).body_text("json")
            })
            .exception_handler::<ValidExtractError<JsonExtractError>, _>(|_, error| {
                let ValidExtractError::Extract(JsonExtractError::Validation(errors)) = error else {
                    panic!("deserialization remains extraction, not model validation");
                };
                assert_eq!(errors.errors[0].error_type, "json_type");
                Response::with_status(StatusCode::FORBIDDEN).body_text("valid")
            })
            .build(),
    );
    let body = json!({"items": [{"qty": "bad"}]});
    let whole = client.post("/nested-whole").json(&body).send();
    assert_eq!(whole.status_code(), 400);
    assert_eq!(whole.text(), "json");
    let embedded = json!({"order": body});
    for (path, status, message) in [
        ("/nested-embedded", 409, "aggregate"),
        ("/nested-provider", 403, "valid"),
    ] {
        let response = client.post(path).json(&embedded).send();
        assert_eq!(response.status_code(), status, "{path}");
        assert_eq!(response.text(), message);
    }
}
