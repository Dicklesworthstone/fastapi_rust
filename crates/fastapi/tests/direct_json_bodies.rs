//! Exercise direct JSON request bodies through generated routes.
#![allow(clippy::unused_async)]
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use serde_json::{Value, json};

#[derive(Deserialize, JsonSchema, Validate)]
struct Order {
    #[validate(range(min = 1))]
    quantity: u32,
}

#[post("/whole")]
async fn whole(#[body(validate)] order: Order) -> Json<u32> {
    Json(order.quantity)
}

#[post("/amount")]
async fn amount(#[body] amount: Option<u64>) -> Json<Option<u64>> {
    Json(amount)
}

#[post("/combined")]
async fn combined(
    #[body(validate, alias = "line")] order: Option<Order>,
    #[body] count: u32,
    Json(label): Json<String>,
) -> Json<String> {
    Json(format!("{:?}/{count}/{label}", order.map(|value| value.quantity)))
}

fn client() -> TestClient<App> {
    TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(whole_route())
            .route_entry(amount_route())
            .route_entry(combined_route())
            .build(),
    )
}

#[test]
fn whole_models_and_optional_scalars_read_the_body() {
    let _direct = whole(Order { quantity: 2 });
    let client = client();
    let response = client.post("/whole").json(&json!({"quantity": 2})).send();
    assert_eq!(response.json::<u32>().unwrap(), 2);
    let invalid = client.post("/whole").json(&json!({"quantity": 0})).send();
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(invalid.json::<Value>().unwrap()["detail"][0]["loc"], json!(["body", "quantity"]));
    let present = client.post("/amount?amount=1").json(&u64::MAX).send();
    assert_eq!(present.json::<u64>().unwrap(), u64::MAX);
    let missing = client.post("/amount?amount=1").send();
    assert_eq!(missing.status(), StatusCode::OK);
    assert_eq!(missing.json::<Value>().unwrap(), Value::Null);
    assert_eq!(client.post("/amount").json(&"invalid").send().status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[test]
fn mixed_body_fields_share_validation_and_keep_their_wire_names() {
    let client = client();
    for (body, expected) in [
        (json!({"line":{"quantity":3}, "count":4, "label":"a"}), "Some(3)/4/a"),
        (json!({"count":4, "label":"b"}), "None/4/b"),
        (json!({"line":null, "count":4, "label":"c"}), "None/4/c"),
    ] {
        let response = client.post("/combined").json(&body).send();
        assert_eq!(response.json::<String>().unwrap(), expected);
    }
    let invalid = client.post("/combined").json(&json!({"line":{"quantity":0}, "count":"bad"})).send();
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let errors = invalid.json::<Value>().unwrap();
    let paths: Vec<_> = errors["detail"].as_array().unwrap().iter().map(|e| &e["loc"]).collect();
    assert_eq!(json!(paths), json!([["body","line","quantity"], ["body","count"], ["body","label"]]));
}

#[test]
fn document_whole_and_embedded_schemas_instead_of_query_parameters() {
    let spec: Value = client().get("/openapi.json").send().json().unwrap();
    let whole = &spec["paths"]["/whole"]["post"]["requestBody"];
    assert_eq!(whole["required"], true);
    assert!(whole["content"]["application/json"]["schema"]["$ref"].as_str().unwrap().contains("Order"));
    let amount = &spec["paths"]["/amount"]["post"];
    assert!(amount["parameters"].as_array().is_none_or(Vec::is_empty));
    assert_ne!(amount["requestBody"]["required"], true);
    let fields = &spec["paths"]["/combined"]["post"]["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(fields["required"], json!(["count", "label"]));
    assert!(fields["properties"].get("line").is_some());
    assert_eq!(fields["properties"]["count"]["type"], "integer");
}

#[post("/upload-proof")]
async fn upload_proof(trailers: RequestTrailers, #[body] value: String) -> Json<String> {
    let mut result = value;
    if let Some(fields) = trailers.get() {
        for proof in fields.get_all("x-proof") {
            result.push('/');
            result.push_str(&String::from_utf8_lossy(proof));
        }
    }
    Json(result)
}

#[test]
fn typed_trailers_coexist_with_json_body_extraction() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let app = App::builder().route_entry(upload_proof_route()).build();
    let wire = b"POST /upload-proof HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nX-Proof: initial\r\n\r\n6\r\n\"body\"\r\n0\r\nX-Proof: one\r\nX-Proof: two\r\n\r\n";
    let mut request = fastapi_rust::http::Parser::new().parse(wire).unwrap();
    let ctx = RequestContext::new(Cx::for_testing(), 1);
    let response = match std::pin::pin!(app.handle(&ctx, &mut request))
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(response) => response,
        Poll::Pending => panic!("a buffered body and typed trailer handle must be immediately ready"),
    };
    assert_eq!(response.status(), StatusCode::OK);
    let fastapi_rust::ResponseBody::Bytes(bytes) = response.body_ref() else {
        panic!("expected a JSON response");
    };
    assert_eq!(serde_json::from_slice::<String>(bytes).unwrap(), "body/one/two");

    let plain = TestClient::new(app)
        .post("/upload-proof")
        .header("X-Proof", b"initial".to_vec())
        .json(&"body")
        .send();
    assert_eq!(plain.json::<String>().unwrap(), "body");
}
