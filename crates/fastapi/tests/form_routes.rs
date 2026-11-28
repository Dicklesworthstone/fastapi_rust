//! URL-encoded forms through generated route handlers.
#![cfg(feature = "testing")]
#![allow(clippy::unused_async)]

use fastapi_rust::core::{JsonConfig, MultipartConfig, MultipartForm};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;

#[post("/number")]
async fn number(_cx: &Cx, body: Json<u64>) -> Json<u64> {
    body
}

#[test]
fn json_extraction_honors_application_limits_and_media_type() {
    let client = TestClient::new(
        App::builder()
            .config(AppConfig::new().max_body_size(2))
            .state(
                JsonConfig::new()
                    .limit(10)
                    .content_type("application/vnd.number+json"),
            )
            .route_entry(number_route())
            .build(),
    );
    let send = |media_type: &str, body: &str| {
        client
            .post("/number")
            .header_str("content-type", media_type)
            .body_str(body)
            .send()
    };
    let accepted = send("Application/Vnd.Number+Json; charset=utf-8", "42");
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(accepted.json::<u64>().unwrap(), 42);
    assert_eq!(
        send("application/json", "42").status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        send("application/vnd.number+json", "123").status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[post("/upload")]
async fn upload(_cx: &Cx, mut form: MultipartForm) -> String {
    let file = form.take_file("file").unwrap();
    format!("{}:{}", file.size(), file.is_spooled())
}

#[test]
fn multipart_route_uses_configured_file_count_size_and_spool_threshold() {
    let client = TestClient::new(
        App::builder()
            .state(
                MultipartConfig::new()
                    .max_fields(1)
                    .max_file_size(2)
                    .spool_threshold(1),
            )
            .route_entry(upload_route())
            .build(),
    );
    let send = |payload: &str, extra: &str| {
        client
        .post("/upload")
        .header_str("content-type", "multipart/form-data; boundary=b")
        .body_str(&format!("--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\n{payload}\r\n{extra}--b--\r\n"))
        .send()
    };
    let accepted = send("ab", "");
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(accepted.text(), "2:true");
    assert_eq!(send("abc", "").status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        send(
            "ab",
            "--b\r\nContent-Disposition: form-data; name=\"extra\"\r\n\r\nx\r\n"
        )
        .status(),
        StatusCode::BAD_REQUEST
    );
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
struct Order {
    quantity: u16,
    rush: bool,
    #[serde(rename = "item")]
    items: Vec<u32>,
    #[serde(default)]
    note: Option<String>,
}

#[post("/order")]
async fn order(_cx: &Cx, form: Form<Order>) -> Json<Order> {
    Json(form.into_inner())
}

#[test]
fn form_handler_receives_typed_fields_and_ordered_repetitions() {
    let client = TestClient::new(App::builder().route_entry(order_route()).build());
    let response = client
        .post("/order")
        .header_str(
            "content-type",
            "Application/X-Www-Form-Urlencoded; charset=UTF-8",
        )
        .body_str("quantity=2&item=9&rush=on&item=3&quantity=5&note=caf%C3%A9+%26+tea")
        .send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Order>().unwrap(),
        Order {
            quantity: 5,
            rush: true,
            items: vec![9, 3],
            note: Some("café & tea".into()),
        }
    );

    let response = client
        .post("/order")
        .header_str("content-type", "application/x-www-form-urlencoded")
        .body_str("quantity=1&rush=false&item%5B%5D=2&item%5B%5D=1")
        .send();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Order>().unwrap(),
        Order {
            quantity: 1,
            rush: false,
            items: vec![2, 1],
            note: None,
        }
    );
}

#[test]
fn form_handler_rejects_invalid_fields_and_unrelated_media_types() {
    let client = TestClient::new(App::builder().route_entry(order_route()).build());
    for body in [
        "quantity=70000&rush=on&item=1",
        "quantity=1&rush=maybe&item=1",
        "quantity=1&rush=on&item=2&item=oops",
        "quantity=1&item=1",
    ] {
        let response = client
            .post("/order")
            .header_str("content-type", "application/x-www-form-urlencoded")
            .body_str(body)
            .send();
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
    }
    let response = client
        .post("/order")
        .header_str("content-type", "application/x-www-form-urlencoded-extra")
        .body_str("quantity=1&rush=on&item=1")
        .send();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[derive(Deserialize)]
struct PlainForm {
    name: String,
}

#[post("/optional-form")]
async fn optional_form(_cx: &Cx, form: Option<Form<PlainForm>>) -> String {
    form.map(|value| value.into_inner().name)
        .unwrap_or_default()
}

#[test]
fn form_bodies_in_served_openapi_match_the_handler_contract() {
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(order_route())
            .route_entry(optional_form_route())
            .build(),
    );
    let doc = client
        .get("/openapi.json")
        .send()
        .json::<serde_json::Value>()
        .unwrap();
    let media_type = "application/x-www-form-urlencoded";
    let order = &doc["paths"]["/order"]["post"]["requestBody"];
    assert_eq!(order["required"], true);
    assert_eq!(order["content"].as_object().unwrap().len(), 1);
    assert_eq!(
        order["content"][media_type]["schema"]["$ref"],
        "#/components/schemas/Order"
    );
    assert_eq!(
        doc["components"]["schemas"]["Order"]["properties"]["item"]["type"],
        "array"
    );

    let optional = &doc["paths"]["/optional-form"]["post"]["requestBody"];
    assert_eq!(optional["required"], false);
    assert_eq!(optional["content"][media_type]["schema"]["type"], "object");
    assert!(
        optional["content"][media_type]["schema"]
            .get("$ref")
            .is_none()
    );
    let response = client
        .post("/optional-form")
        .header_str("content-type", media_type)
        .body_str("name=hello")
        .send();
    assert_eq!(response.text(), "hello");
}
