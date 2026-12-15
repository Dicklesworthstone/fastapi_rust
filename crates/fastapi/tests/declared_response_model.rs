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

mod route_projection {
    use super::*;
    use fastapi_rust::core::ResponseFieldSelection;

    #[derive(Serialize, Deserialize, JsonSchema, Validate)]
    struct View {
        #[serde(rename(serialize = "public-id", deserialize = "id"))]
        id: u32,
        #[validate(range(ge = 1))]
        internal_score: u32,
        note: Option<String>,
        slots: Vec<Option<u32>>,
    }

    fn source(id: u32, score: u32) -> Value {
        json!({"id": id, "internal_score": score, "note": null, "slots": [null, 2]})
    }

    type Nested = Result<Result<Value, HttpError>, HttpError>;

    #[get(
        "/filtered/{mode}",
        response_model_include = ["public-id", "internal_score", "note", "slots"],
        response_model_exclude = ["internal_score"],
        response_model_exclude_none,
        response_model = Vec<View>,
        status_code = 201,
    )]
    async fn filtered(mode: u32) -> Nested {
        match mode {
            2 => Err(HttpError::forbidden()),
            3 => Ok(Err(HttpError::not_found())),
            _ => Ok(Ok(json!([source(8, mode), source(9, 1)]))),
        }
    }

    #[get(
        "/last",
        response_model = Vec<View>,
        response_model_include = ResponseFieldSelection::items([
            (-1, ResponseFieldSelection::fields(["public-id"]))
        ]),
    )]
    async fn last() -> Json<Vec<Value>> {
        Json(vec![source(1, 1), source(2, 1)])
    }

    fn unexpected_selector() -> ResponseFieldSelection {
        panic!("constructing a projection for an explicit HTTP response")
    }

    #[get(
        "/untouched",
        response_model = View,
        response_model_exclude = unexpected_selector(),
        status_code = 201,
    )]
    async fn untouched() -> Result<Response, HttpError> {
        Ok(Response::with_status(StatusCode::ACCEPTED).body_text("raw"))
    }

    #[test]
    fn flat_selection_validates_hidden_fields_and_preserves_nested_result_errors() {
        let client = TestClient::new(
            App::builder()
                .route_entry(filtered_route())
                .exception_handler::<ResponseValidationError, _>(|_, _| {
                    Response::with_status(StatusCode::CONFLICT).body_text("invalid DTO")
                })
                .build(),
        );
        let ok = client.get("/filtered/1").send();
        assert_eq!(ok.status(), StatusCode::CREATED);
        assert_eq!(ok.json::<Value>().unwrap(), json!([
            {"public-id": 8, "slots": [null, 2]},
            {"public-id": 9, "slots": [null, 2]}
        ]));
        let invalid = client.get("/filtered/0").send();
        assert_eq!(invalid.status(), StatusCode::CONFLICT);
        assert_eq!(invalid.text(), "invalid DTO");
        assert_eq!(client.get("/filtered/2").send().status(), StatusCode::FORBIDDEN);
        assert_eq!(client.get("/filtered/3").send().status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn typed_index_selections_and_explicit_response_bypass() {
        let client = TestClient::new(
            App::builder().route_entry(last_route()).route_entry(untouched_route()).build(),
        );
        let selected = client.get("/last").send();
        assert_eq!(selected.status(), StatusCode::OK);
        assert_eq!(selected.json::<Value>().unwrap(), json!([{"public-id": 2}]));
        let raw = client.get("/untouched").send();
        assert_eq!(raw.status(), StatusCode::ACCEPTED);
        assert_eq!(raw.text(), "raw");
    }

    #[test]
    fn openapi_keeps_full_declared_model_despite_output_filtering() {
        let client = TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(filtered_route())
                .build(),
        );
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let response = &spec["paths"]["/filtered/{mode}"]["get"]["responses"]["201"];
        let model = &response["content"]["application/json"]["schema"]["items"];
        assert!(model["properties"]["internal_score"].is_object());
        assert!(model["properties"]["public-id"].is_object());
    }
}

mod typed_declared_models {
    use super::*;
    use fastapi_rust::ResponseFieldSelection as Selection;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // There is intentionally no Deserialize implementation. Typed output must
    // not be sent through an input codec or require one merely for projection.
    #[derive(Serialize, JsonSchema)]
    struct OutputOnly {
        #[serde(rename(deserialize = "incoming_id", serialize = "itemId"))]
        item_id: u32,
        #[serde(rename(serialize = "displayName"))]
        display_name: &'static str,
        #[serde(skip)]
        validations: Arc<AtomicUsize>,
    }

    impl Validate for OutputOnly {
        fn validate(&self) -> Result<(), ValidationErrors> {
            self.validations.fetch_add(1, Ordering::SeqCst);
            if self.item_id == 0 {
                Err(ValidationErrors::single(
                    ValidationError::greater_than_equal(
                        fastapi_rust::core::error::loc::body_field("itemId"),
                        1,
                    ),
                ))
            } else {
                Ok(())
            }
        }
    }

    fn output(id: u32, validations: Arc<AtomicUsize>) -> OutputOnly {
        OutputOnly {
            item_id: id,
            display_name: "visible",
            validations,
        }
    }

    type OutputAlias = OutputOnly;
    type OutputRows = Vec<Option<Box<OutputAlias>>>;
    type Reply = Result<Result<OutputRows, TypedFailure>, TypedFailure>;

    #[derive(Debug)]
    struct TypedFailure(&'static str);

    impl IntoResponse for TypedFailure {
        fn into_response(self) -> Response {
            Response::with_status(StatusCode::BAD_REQUEST).body_text(self.0)
        }
    }

    #[get("/typed/{id}", response_model = OutputAlias, status_code = 201)]
    async fn typed(
        id: u32,
        State(validations): State<Arc<AtomicUsize>>,
        response: ResponseContext,
    ) -> OutputAlias {
        response.set_header("x-value", b"typed".to_vec());
        if id == 1 {
            response.set_status(StatusCode::ACCEPTED);
        }
        output(id, validations)
    }

    #[get("/typed-empty", response_model = OutputOnly, status_code = 204)]
    async fn typed_empty(State(validations): State<Arc<AtomicUsize>>) -> OutputOnly {
        output(1, validations)
    }

    #[get("/typed-results/{mode}", response_model = OutputRows, status_code = 201)]
    async fn typed_results(
        mode: u32,
        State(validations): State<Arc<AtomicUsize>>,
        response: ResponseContext,
    ) -> Reply {
        response.set_header("x-value", b"typed".to_vec());
        match mode {
            0 => Err(TypedFailure("outer")),
            1 => Ok(Err(TypedFailure("inner"))),
            _ => Ok(Ok(vec![Some(Box::new(output(7, validations))), None])),
        }
    }

    #[derive(Serialize, JsonSchema, Validate, ResponseModelAliases)]
    struct PolicyRow {
        #[serde(rename = "itemId")]
        #[validate(range(min = 1))]
        id: u32,
        #[serde(rename = "displayName")]
        display_name: &'static str,
        #[serde(rename = "privateKey")]
        credential: &'static str,
        note: Option<&'static str>,
    }

    fn row(id: u32) -> PolicyRow {
        PolicyRow {
            id,
            display_name: "visible",
            credential: "private",
            note: None,
        }
    }

    type PolicyRows = Vec<PolicyRow>;

    #[get(
        "/typed-policy/{bad}", response_model = PolicyRows,
        response_model_by_alias = false, response_model_exclude_none,
        response_model_include = Selection::items([
            (0, Selection::All),
            (-1, Selection::fields(["id", "display_name", "credential", "note"])),
        ]),
    )]
    async fn typed_policy(bad: bool) -> ValidatedResponse<PolicyRows> {
        let instance = ResponseModelConfig::new()
            .exclude(["privateKey".to_owned()].into_iter().collect())
            .exclude_selection(Selection::items([(0, Selection::All)]));
        ValidatedResponse::new(vec![row(u32::from(!bad)), row(2), row(3)]).with_config(instance)
    }

    #[get(
        "/typed-naming", response_model = PolicyRow,
        response_model_exclude = ["displayName"],
    )]
    async fn typed_naming() -> Result<ValidatedResponse<PolicyRow>, TypedFailure> {
        Ok(ValidatedResponse::new(row(5)).with_config(
            ResponseModelConfig::new()
                .with_aliases_from::<PolicyRow>()
                .exclude(["credential".to_owned()].into_iter().collect())
                .exclude_none(true),
        ))
    }

    fn unexpected_policy() -> Selection {
        panic!("evaluating model policy for an error or explicit response")
    }

    #[get(
        "/typed-raw/{error}", response_model = OutputOnly,
        response_model_exclude = unexpected_policy(), status_code = 201,
    )]
    async fn typed_raw(error: bool) -> Result<Response, TypedFailure> {
        if error {
            Err(TypedFailure("raw error"))
        } else {
            Ok(Response::with_status(StatusCode::ACCEPTED).body_text("raw response"))
        }
    }

    fn application(validations: Arc<AtomicUsize>) -> AppBuilder {
        App::builder()
            .state(validations)
            .route_entry(typed_route())
            .route_entry(typed_empty_route())
            .route_entry(typed_results_route())
            .route_entry(typed_policy_route())
            .route_entry(typed_naming_route())
            .route_entry(typed_raw_route())
            .exception_handler::<TypedFailure, _>(|_, error| {
                Response::with_status(StatusCode::BAD_GATEWAY).body_text(error.0)
            })
            .exception_handler::<ResponseValidationError, _>(|_, _| {
                Response::with_status(StatusCode::CONFLICT).body_text("invalid typed output")
            })
    }

    #[test]
    fn typed_models_validate_once_and_keep_status_metadata_and_output_names() {
        let validations = Arc::new(AtomicUsize::new(0));
        let client = TestClient::new(application(Arc::clone(&validations)).build());
        for (id, status) in [(1, StatusCode::ACCEPTED), (2, StatusCode::CREATED)] {
            let response = client.get(&format!("/typed/{id}")).send();
            assert_eq!(response.status(), status);
            assert_eq!(response.header_str("x-value"), Some("typed"));
            assert_eq!(
                response.json::<Value>().unwrap(),
                json!({
                    "itemId": id, "displayName": "visible",
                })
            );
        }
        assert_eq!(validations.load(Ordering::SeqCst), 2);
        let invalid = client.get("/typed/0").send();
        assert_eq!(invalid.status(), StatusCode::CONFLICT);
        assert_eq!(invalid.header_str("x-value"), None);
        assert_eq!(validations.load(Ordering::SeqCst), 3);
        let empty = client.get("/typed-empty").send();
        assert_eq!(empty.status(), StatusCode::NO_CONTENT);
        assert!(empty.text().is_empty());
        assert_eq!(validations.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn typed_collection_aliases_keep_nested_result_error_dispatch() {
        let validations = Arc::new(AtomicUsize::new(0));
        let client = TestClient::new(application(Arc::clone(&validations)).build());
        for (mode, message) in [(0, "outer"), (1, "inner")] {
            let response = client.get(&format!("/typed-results/{mode}")).send();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_eq!(response.text(), message);
            assert_eq!(response.header_str("x-value"), None);
        }
        assert_eq!(validations.load(Ordering::SeqCst), 0);
        let response = client.get("/typed-results/2").send();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!([
                {"itemId": 7, "displayName": "visible"}, null,
            ])
        );
        assert_eq!(validations.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn typed_instance_and_route_policies_cannot_reveal_secrets_or_shift_indices() {
        let client = TestClient::new(application(Arc::new(AtomicUsize::new(0))).build());
        assert_eq!(
            client
                .get("/typed-policy/false")
                .send()
                .json::<Value>()
                .unwrap(),
            json!([{"id": 3, "display_name": "visible"}])
        );
        // Even the first item, which is excluded by the combined selection,
        // must validate before projection can remove it.
        assert_eq!(
            client.get("/typed-policy/true").send().status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            client.get("/typed-naming").send().json::<Value>().unwrap(),
            json!({"id": 5})
        );
    }

    #[test]
    fn typed_declared_models_preserve_explicit_responses_and_lazy_error_paths() {
        let client = TestClient::new(application(Arc::new(AtomicUsize::new(0))).build());
        let raw = client.get("/typed-raw/false").send();
        assert_eq!(raw.status(), StatusCode::ACCEPTED);
        assert_eq!(raw.text(), "raw response");
        let error = client.get("/typed-raw/true").send();
        assert_eq!(error.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(error.text(), "raw error");
    }

    #[test]
    fn typed_declared_models_publish_full_output_contracts() {
        let validations = Arc::new(AtomicUsize::new(0));
        let app = application(Arc::clone(&validations))
            .openapi(fastapi_rust::OpenApiConfig::new())
            .build();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let served = TestClient::new(app)
            .get("/openapi.json")
            .send()
            .json::<Value>()
            .unwrap();
        assert_eq!(exported, served);
        let model = &served["paths"]["/typed/{id}"]["get"]["responses"]["201"]["content"]["application/json"]
            ["schema"];
        let model = model["$ref"].as_str().map_or(model, |reference| {
            served
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap()
        });
        assert!(model["properties"]["itemId"].is_object());
        assert!(model["properties"]["displayName"].is_object());
        assert!(model["properties"].get("incoming_id").is_none());
        assert!(model["properties"].get("validations").is_none());
        assert_eq!(validations.load(Ordering::SeqCst), 0);
    }
}

mod route_aliases_and_defaults {
    use super::*;

    #[derive(Default, Serialize, Deserialize, JsonSchema, Validate)]
    struct Child {
        #[serde(rename = "displayName")]
        display_name: String,
        marker: u32,
    }

    #[derive(Default, Serialize, Deserialize, JsonSchema, Validate, ResponseModelAliases)]
    #[serde(default)]
    struct Item {
        #[serde(rename(deserialize = "incoming_id", serialize = "itemId"))]
        #[validate(range(ge = 1))]
        item_id: u32,
        #[serde(rename = "displayName")]
        display_name: String,
        #[serde(rename(deserialize = "active", serialize = "isActive"))]
        active: bool,
        #[validate(nested)]
        child: Child,
        note: Option<String>,
    }

    type Collection = Vec<Option<Box<Item>>>;
    type NestedResult = Result<Result<Value, HttpError>, HttpError>;

    fn source(id: u32) -> Value {
        json!({
            "incoming_id": id,
            "displayName": "outer",
            "child": {"displayName": "child", "marker": 0},
        })
    }

    #[get(
        "/canonical/{mode}", response_model = Collection,
        response_model_by_alias = false, response_model_exclude_defaults,
        status_code = 201,
    )]
    async fn canonical(mode: u32) -> NestedResult {
        match mode {
            0 => Err(HttpError::forbidden()),
            1 => Ok(Err(HttpError::not_found())),
            2 => Ok(Ok(json!([source(0)]))),
            3 => Ok(Ok(json!([]))),
            _ => Ok(Ok(
                json!([source(7), null, {"incoming_id": 8, "active": true}]),
            )),
        }
    }

    #[get(
        "/aliased", response_model = Collection,
        response_model_by_alias, response_model_exclude_defaults = true,
        response_model_exclude = ["display_name"],
    )]
    async fn aliased() -> Value {
        json!([source(7), null, {"incoming_id": 8, "active": true}])
    }

    #[get("/serialized", response_model = Collection, response_model_exclude_defaults)]
    async fn serialized() -> Value {
        json!([source(7)])
    }

    // An explicit false flag must not introduce Default or alias metadata bounds.
    #[get("/defaults-disabled", response_model = PublicRow, response_model_exclude_defaults = false)]
    async fn defaults_disabled() -> Value {
        json!({"internal_id": 9})
    }

    #[derive(Serialize, Deserialize, JsonSchema, Validate, ResponseModelAliases)]
    struct LazyDefaults {
        value: u32,
    }

    impl Default for LazyDefaults {
        fn default() -> Self {
            panic!("constructing defaults for documentation, an error or an explicit response")
        }
    }

    #[get(
        "/raw/{error}", response_model = LazyDefaults,
        response_model_by_alias = false, response_model_exclude_defaults,
        status_code = 201,
    )]
    async fn raw(error: bool) -> Result<Response, HttpError> {
        if error {
            Err(HttpError::forbidden())
        } else {
            Ok(Response::with_status(StatusCode::ACCEPTED).body_text("raw response"))
        }
    }

    #[derive(Default, Deserialize, JsonSchema, Validate, ResponseModelAliases)]
    struct UnserializableDefault {
        value: u32,
    }

    impl Serialize for UnserializableDefault {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::{Error as _, SerializeStruct as _};
            if self.value == 0 {
                return Err(S::Error::custom("default cannot be serialized"));
            }
            let mut output = serializer.serialize_struct("UnserializableDefault", 1)?;
            output.serialize_field("value", &self.value)?;
            output.end()
        }
    }

    #[get(
        "/invalid-default", response_model = UnserializableDefault,
        response_model_exclude_defaults,
    )]
    async fn invalid_default() -> Value {
        json!({"value": 1})
    }

    fn application() -> AppBuilder {
        App::builder()
            .route_entry(canonical_route())
            .route_entry(aliased_route())
            .route_entry(serialized_route())
            .route_entry(defaults_disabled_route())
            .route_entry(raw_route())
            .route_entry(invalid_default_route())
            .exception_handler::<ResponseValidationError, _>(|_, _| {
                Response::with_status(StatusCode::CONFLICT).body_text("invalid output model")
            })
    }

    #[test]
    fn aliases_and_defaults_follow_the_root_model_through_collection_aliases() {
        let client = TestClient::new(application().build());
        let response = client.get("/canonical/4").send();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!([
                {
                    "item_id": 7, "display_name": "outer",
                    "child": {"displayName": "child", "marker": 0},
                },
                null,
                {"item_id": 8, "active": true},
            ])
        );
        assert_eq!(
            client.get("/canonical/3").send().json::<Value>().unwrap(),
            json!([])
        );
    }

    #[test]
    fn aliased_output_uses_canonical_selectors_and_preserves_nested_field_names() {
        let client = TestClient::new(application().build());
        assert_eq!(
            client.get("/aliased").send().json::<Value>().unwrap(),
            json!([
                {"itemId": 7, "child": {"displayName": "child", "marker": 0}},
                null,
                {"itemId": 8, "isActive": true},
            ])
        );
        assert_eq!(
            client.get("/serialized").send().json::<Value>().unwrap(),
            json!([
                {
                    "itemId": 7, "displayName": "outer",
                    "child": {"displayName": "child", "marker": 0},
                },
            ])
        );
        assert_eq!(
            client
                .get("/defaults-disabled")
                .send()
                .json::<Value>()
                .unwrap(),
            json!({"id": 9})
        );
    }

    #[test]
    fn defaults_do_not_bypass_validation_or_change_nested_result_errors() {
        let client = TestClient::new(application().build());
        assert_eq!(
            client.get("/canonical/0").send().status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client.get("/canonical/1").send().status(),
            StatusCode::NOT_FOUND
        );
        for path in ["/canonical/2", "/invalid-default"] {
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
            assert_eq!(response.text(), "invalid output model");
        }
    }

    #[test]
    fn defaults_are_lazy_and_explicit_responses_keep_their_status_and_body() {
        let app = application()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .build();
        let _ = app.openapi_builder().build();
        let client = TestClient::new(app);
        assert_eq!(client.get("/openapi.json").send().status(), StatusCode::OK);
        let response = client.get("/raw/false").send();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(response.text(), "raw response");
        assert_eq!(
            client.get("/raw/true").send().status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn output_filters_keep_the_full_declared_serialization_schema() {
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
        let items = &served["paths"]["/canonical/{mode}"]["get"]["responses"]["201"]["content"]["application/json"]
            ["schema"]["items"];
        let model = items["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["type"] != "null")
            .unwrap();
        let model = model["$ref"].as_str().map_or(model, |reference| {
            served
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap()
        });
        assert!(model["properties"]["itemId"].is_object());
        assert!(model["properties"]["isActive"].is_object());
        assert!(model["properties"].get("item_id").is_none());
        assert!(model["properties"].get("incoming_id").is_none());
        assert!(model["properties"].get("note").is_some());
    }
}
