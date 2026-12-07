//! A public DTO controls the output of a route returning a different source type.
#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use serde_json::{Value, json};

// The source requires neither a JSON schema nor output validation.
#[derive(Serialize)]
struct DatabaseRow {
    internal_id: u64,
    credential: &'static str,
}

#[derive(Serialize, Deserialize, JsonSchema, Validate)]
struct PublicRow {
    #[serde(rename(deserialize = "internal_id", serialize = "id"))]
    #[validate(range(min = 1))]
    id: u64,
}

// Aliases preserve Result's error branch and Json's payload semantics.
type Rows = Result<Json<Vec<DatabaseRow>>, HttpError>;

#[get("/rows/{id}", response_model = Vec<PublicRow>, status_code = 201)]
async fn rows(Path(id): Path<u64>, response: ResponseContext) -> Rows {
    response.set_header("x-success", b"yes".to_vec());
    if id == 13 {
        return Err(HttpError::forbidden());
    }
    Ok(Json(vec![DatabaseRow {
        internal_id: id,
        credential: "private",
    }]))
}

#[get("/malformed", response_model = PublicRow, response(200, PublicRow, "Public row"))]
async fn malformed() -> Value {
    json!({"credential": "private"})
}

#[get("/explicit", response_model = PublicRow, status_code = 201)]
async fn explicit() -> Response {
    Response::with_status(StatusCode::ACCEPTED).body_text("explicit")
}

fn application() -> AppBuilder {
    App::builder()
        .route_entry(rows_route())
        .route_entry(malformed_route())
        .route_entry(explicit_route())
}

#[test]
fn projects_and_validates_only_the_success_payload() {
    let client = TestClient::new(application().build());
    let projected = client.get("/rows/4").send();
    assert_eq!(projected.status(), StatusCode::CREATED);
    assert_eq!(projected.header_str("x-success"), Some("yes"));
    assert_eq!(projected.json::<Value>().unwrap(), json!([{"id": 4}]));

    for (path, status) in [
        ("/rows/13", StatusCode::FORBIDDEN),
        ("/rows/0", StatusCode::INTERNAL_SERVER_ERROR),
        ("/malformed", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let response = client.get(path).send();
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(response.header_str("x-success"), None);
        assert!(!response.text().contains("private"));
    }
    let explicit = client.get("/explicit").send();
    assert_eq!(explicit.status(), StatusCode::ACCEPTED);
    assert_eq!(explicit.text(), "explicit");
}

#[test]
fn both_output_shape_and_value_failures_reach_typed_exception_handler() {
    let client = TestClient::new(
        application()
            .exception_handler::<ResponseValidationError, _>(|_, _| {
                Response::with_status(StatusCode::CONFLICT).body_text("invalid response")
            })
            .build(),
    );
    for path in ["/rows/0", "/malformed"] {
        let response = client.get(path).send();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
        assert_eq!(response.text(), "invalid response");
        assert_eq!(response.header_str("x-success"), None);
    }
}

#[test]
fn schema_describes_declared_dto_with_its_output_names() {
    let app = application()
        .openapi(fastapi_rust::OpenApiConfig::new())
        .build();
    let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
    let served = TestClient::new(app)
        .get("/openapi.json")
        .send()
        .json::<Value>()
        .unwrap();
    assert_eq!(served, exported);
    let responses = &served["paths"]["/rows/{id}"]["get"]["responses"];
    let array = &responses["201"]["content"]["application/json"]["schema"];
    assert_eq!(array["type"], "array");
    let model = &array["items"];
    assert_eq!(model["required"], json!(["id"]));
    assert_eq!(model["properties"].as_object().unwrap().len(), 1);
    assert!(model["properties"].get("id").is_some());
    assert!(responses.get("200").is_none());
    assert_eq!(
        served["paths"]["/malformed"]["get"]["responses"]["200"]["description"],
        "Public row"
    );
}
