//! URL-encoded forms through generated route handlers.
#![cfg(feature = "testing")]
#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;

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
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let response = client
        .post("/order")
        .header_str("content-type", "application/x-www-form-urlencoded-extra")
        .body_str("quantity=1&rush=on&item=1")
        .send();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}
