//! Named function-provider bodies compose with ordinary route extraction.
#![allow(clippy::unnecessary_wraps, clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{FormExtractError, JsonExtractError, OpenApiConfig};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug)]
enum JsonInputError {
    Read(JsonExtractError),
    Fields(ValidationErrors),
}

impl From<JsonExtractError> for JsonInputError {
    fn from(error: JsonExtractError) -> Self {
        Self::Read(error)
    }
}

impl From<ValidationErrors> for JsonInputError {
    fn from(error: ValidationErrors) -> Self {
        Self::Fields(error)
    }
}

impl IntoResponse for JsonInputError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        match self {
            Self::Read(error) => error.into_validation_errors().map_err(Self::Read),
            Self::Fields(errors) => Ok(errors),
        }
    }

    fn into_response(self) -> Response {
        match self {
            Self::Read(error) => error.into_response(),
            Self::Fields(errors) => errors.into_response(),
        }
    }
}

#[derive(Deserialize, JsonSchema, Validate)]
struct SelectedItem {
    #[validate(length(min = 3))]
    name: String,
}

#[depends(provider = Selection)]
fn selection(
    #[body(alias = "item", validate)] selected: SelectedItem,
    #[body] count: u128,
    #[body] note: Option<String>,
) -> Result<String, JsonInputError> {
    Ok(format!(
        "{}:{count}:{}",
        selected.name,
        note.unwrap_or_default()
    ))
}

#[depends(provider = RepeatedSelection)]
fn repeated_selection(
    first: Depends<Selection>,
    fresh: Depends<Selection, NoCache>,
) -> Result<[String; 2], JsonInputError> {
    Ok([first.into_inner().0, fresh.into_inner().0])
}

#[derive(Deserialize, JsonSchema)]
struct HandlerFields {
    handled: String,
}

#[post("/named-provider-first")]
async fn provider_first(
    selected: Depends<RepeatedSelection>,
    body: Json<HandlerFields>,
) -> Json<([String; 2], String)> {
    Json((selected.into_inner().0, body.0.handled))
}

#[post("/named-handler-first")]
async fn handler_first(
    body: Json<HandlerFields>,
    selected: Depends<RepeatedSelection>,
) -> Json<([String; 2], String)> {
    Json((selected.into_inner().0, body.0.handled))
}

#[post("/named-provider-only")]
async fn provider_only(selected: Depends<Selection>) -> Json<String> {
    Json(selected.into_inner().0)
}

fn json_app() -> App {
    App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(provider_first_route())
        .route_entry(handler_first_route())
        .route_entry(provider_only_route())
        .build()
}

fn field_contracts<'a>(schema: &'a Value, name: &str) -> Vec<&'a Value> {
    let mut contracts = Vec::new();
    if schema["properties"].get(name).is_some() {
        contracts.push(schema);
    }
    if let Some(conjunction) = schema["allOf"].as_array() {
        for member in conjunction {
            contracts.extend(field_contracts(member, name));
        }
    }
    contracts
}

#[test]
fn named_json_providers_preserve_wide_numbers_and_reuse_streams_through_nested_nocache_inputs() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let number = u128::MAX;
    assert_eq!(
        selection(
            SelectedItem {
                name: "direct".into()
            },
            number,
            None
        )
        .unwrap(),
        format!("direct:{number}:"),
    );
    for path in ["/named-provider-first", "/named-handler-first"] {
        let bytes = format!(
            "{{\"item\":{{\"name\":\"streamed\"}},\"count\":{number},\"note\":null,\"handled\":\"ok\"}}"
        );
        let reads = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&reads);
        let chunks = bytes
            .as_bytes()
            .chunks(11)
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
        let app = json_app();
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let response = match std::pin::pin!(app.handle(&ctx, &mut request))
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(response) => response,
            Poll::Pending => panic!("the ready body should complete in one poll"),
        };
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let fastapi_core::ResponseBody::Bytes(body) = response.into_parts().2 else {
            panic!("JSON response bytes");
        };
        let expected = format!("streamed:{number}:");
        assert_eq!(
            serde_json::from_slice::<([String; 2], String)>(&body).unwrap(),
            ([expected.clone(), expected], "ok".to_owned()),
        );
        assert_eq!(reads.load(Ordering::SeqCst), expected_reads);
    }
}

#[test]
fn named_provider_schemas_keep_aliases_requiredness_nulls_and_component_definitions() {
    let app = json_app();
    let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    for path in [
        "/named-provider-only",
        "/named-provider-first",
        "/named-handler-first",
    ] {
        let body = &spec["paths"][path]["post"]["requestBody"];
        assert_eq!(body["required"], true);
        let schema = &body["content"]["application/json"]["schema"];
        let item = field_contracts(schema, "item");
        assert_eq!(
            item.len(),
            1,
            "nested and NoCache consumers share a contract"
        );
        assert_eq!(item[0]["required"], json!(["item"]));
        let reference = item[0]["properties"]["item"]["$ref"].as_str().unwrap();
        let definition = spec.pointer(reference.strip_prefix('#').unwrap()).unwrap();
        assert_eq!(definition["properties"]["name"]["type"], "string");
        assert_eq!(
            field_contracts(schema, "count")[0]["required"],
            json!(["count"])
        );
        let note = field_contracts(schema, "note");
        assert_eq!(note.len(), 1);
        assert_eq!(
            note[0]["properties"]["note"],
            json!({
                "anyOf": [{"type": "string"}, {"type": "null"}]
            })
        );
        assert!(note[0]["required"].as_array().is_none_or(Vec::is_empty));
        assert!(field_contracts(schema, "selected").is_empty());
    }
    // The provider explicitly converts its two real rejection types. That
    // unknown conversion does not invent an automatic 422 contract.
    assert!(
        spec["paths"]["/named-provider-only"]["post"]["responses"]
            .get("422")
            .is_none()
    );
}

#[test]
fn named_json_errors_keep_their_field_and_nested_validation_locations() {
    let client = TestClient::new(json_app());
    for (body, location) in [
        (json!({"count": 1}), json!(["body", "item"])),
        (
            json!({"item": {"name": "x"}, "count": 1}),
            json!(["body", "item", "name"]),
        ),
        (
            json!({"item": {"name": "valid"}, "count": "bad"}),
            json!(["body", "count"]),
        ),
        (
            json!({"item": {"name": "valid"}, "count": 1, "note": 4}),
            json!(["body", "note"]),
        ),
    ] {
        let response = client.post("/named-provider-only").json(&body).send();
        assert_eq!(response.status_code(), 422);
        assert_eq!(
            response.json::<Value>().unwrap()["detail"][0]["loc"],
            location
        );
    }
    assert_eq!(
        client
            .post("/named-provider-only")
            .header("content-type", "text/plain")
            .body_str("{}")
            .send()
            .status_code(),
        415
    );
    let malformed = client
        .post("/named-provider-only")
        .header("content-type", "application/json")
        .body_str("{")
        .send();
    assert_eq!(malformed.status_code(), 422);
    assert_eq!(
        malformed.json::<Value>().unwrap()["detail"][0]["loc"],
        json!(["body"])
    );
}

#[depends(provider = ExplicitPair)]
fn explicit_pair(
    Json(number): Json<u32>,
    message: Option<Json<String>>,
) -> Result<(u32, Option<String>), JsonInputError> {
    Ok((number, message.map(Json::into_inner)))
}

#[post("/explicit-json-provider")]
async fn explicit_json_provider(pair: Depends<ExplicitPair>) -> Json<(u32, Option<String>)> {
    Json(pair.into_inner().0)
}

#[depends(provider = OptionalFields)]
fn optional_fields(
    #[body(embed)] number: Option<u32>,
    #[body] message: Option<String>,
) -> Result<(Option<u32>, Option<String>), JsonInputError> {
    Ok((number, message))
}

#[post("/optional-named-provider")]
async fn optional_named_provider(
    fields: Depends<OptionalFields>,
) -> Json<(Option<u32>, Option<String>)> {
    Json(fields.into_inner().0)
}

#[test]
fn explicit_json_inputs_embed_by_name_and_optional_fields_distinguish_absence_from_invalid_values()
{
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(explicit_json_provider_route())
        .route_entry(optional_named_provider_route())
        .build();
    let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    assert_eq!(
        spec["paths"]["/optional-named-provider"]["post"]["requestBody"]["required"],
        false
    );
    let client = TestClient::new(app);
    assert_eq!(
        explicit_pair(Json(4), Some(Json("direct".into()))).unwrap(),
        (4, Some("direct".into()))
    );
    assert_eq!(
        client
            .post("/explicit-json-provider")
            .json(&json!({"number": 7, "message": "present"}))
            .send()
            .json::<(u32, Option<String>)>()
            .unwrap(),
        (7, Some("present".into()))
    );
    assert_eq!(
        client
            .post("/optional-named-provider")
            .send()
            .json::<(Option<u32>, Option<String>)>()
            .unwrap(),
        (None, None)
    );
    for body in [json!({}), json!({"number": null, "message": null})] {
        assert_eq!(
            client
                .post("/optional-named-provider")
                .json(&body)
                .send()
                .json::<(Option<u32>, Option<String>)>()
                .unwrap(),
            (None, None)
        );
    }
    assert_eq!(
        client
            .post("/optional-named-provider")
            .json(&json!({"number": 7}))
            .send()
            .json::<(Option<u32>, Option<String>)>()
            .unwrap(),
        (Some(7), None)
    );
    for invalid in [json!(null), json!({"number": "bad"})] {
        assert_eq!(
            client
                .post("/optional-named-provider")
                .json(&invalid)
                .send()
                .status_code(),
            422
        );
    }
}

#[depends(provider = WholeNumber)]
fn whole_number(#[body] value: Option<u128>) -> Result<Option<String>, JsonExtractError> {
    Ok(value.map(|number| number.to_string()))
}

#[post("/whole-number-provider")]
async fn whole_number_provider(number: Depends<WholeNumber>) -> Json<Option<String>> {
    Json(number.into_inner().0)
}

#[depends(provider = CheckedItem)]
fn checked_item(
    #[body(validate)] item: SelectedItem,
) -> Result<String, ValidExtractError<JsonExtractError>> {
    Ok(item.name)
}

#[post("/checked-item-provider")]
async fn checked_item_provider(item: Depends<CheckedItem>) -> Json<String> {
    Json(item.into_inner().0)
}

#[test]
fn single_direct_body_values_remain_whole_documents_with_original_error_types() {
    let client = TestClient::new(
        App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(whole_number_provider_route())
            .route_entry(checked_item_provider_route())
            .build(),
    );
    for absent in [None, Some("null")] {
        let request = client.post("/whole-number-provider");
        let response = if let Some(body) = absent {
            request
                .header("content-type", "application/json")
                .body_str(body)
                .send()
        } else {
            request.send()
        };
        assert_eq!(response.json::<Option<String>>().unwrap(), None);
    }
    let number = u128::MAX.to_string();
    assert_eq!(
        client
            .post("/whole-number-provider")
            .header("content-type", "application/json")
            .body_str(&number)
            .send()
            .json::<Option<String>>()
            .unwrap(),
        Some(number)
    );
    assert_eq!(
        client
            .post("/checked-item-provider")
            .json(&json!({"name":"valid"}))
            .send()
            .json::<String>()
            .unwrap(),
        "valid"
    );
    let invalid = client
        .post("/checked-item-provider")
        .json(&json!({"name":"x"}))
        .send();
    assert_eq!(invalid.status_code(), 422);
    assert_eq!(
        invalid.json::<Value>().unwrap()["detail"][0]["loc"],
        json!(["body", "name"])
    );
}

#[derive(Debug)]
struct MappedInputError(&'static str);

impl From<JsonExtractError> for MappedInputError {
    fn from(_: JsonExtractError) -> Self {
        Self("body read rejected")
    }
}

impl From<ValidationErrors> for MappedInputError {
    fn from(_: ValidationErrors) -> Self {
        Self("named field rejected")
    }
}

impl IntoResponse for MappedInputError {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::BAD_REQUEST).body_text(self.0)
    }
}

#[depends(provider = MappedNumber)]
fn mapped_number(#[body(embed)] number: u32) -> Result<u32, MappedInputError> {
    Ok(number)
}

#[post("/mapped-number-provider")]
async fn mapped_number_provider(number: Depends<MappedNumber>) -> Json<u32> {
    Json(number.into_inner().0)
}

#[test]
fn named_provider_errors_use_declared_conversions_and_exact_exception_handlers() {
    for custom in [false, true] {
        let mut builder = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(mapped_number_provider_route());
        if custom {
            builder = builder.exception_handler::<MappedInputError, _>(|_, error| {
                Response::with_status(StatusCode::CONFLICT).body_text(error.0)
            });
        }
        let app = builder.build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        assert!(
            spec["paths"]["/mapped-number-provider"]["post"]["responses"]
                .get("422")
                .is_none()
        );
        let client = TestClient::new(app);
        for (body, message) in [("{}", "named field rejected"), ("{", "body read rejected")] {
            let response = client
                .post("/mapped-number-provider")
                .header("content-type", "application/json")
                .body_str(body)
                .send();
            assert_eq!(response.status_code(), if custom { 409 } else { 400 });
            assert_eq!(response.text(), message);
        }
        assert_eq!(
            client
                .post("/mapped-number-provider")
                .json(&json!({"number": 9}))
                .send()
                .json::<u32>()
                .unwrap(),
            9
        );
    }
}

#[depends(provider = FormSelection)]
async fn form_selection(
    #[form(alias = "tag")] tags: Vec<String>,
    #[form] page: Option<u32>,
    #[form] token: String,
) -> Result<(Vec<String>, Option<u32>, String), FormExtractError> {
    Ok((tags, page, token))
}

#[derive(Deserialize, JsonSchema)]
struct TokenForm {
    token: String,
}

#[post("/named-form-provider")]
async fn named_form_provider(
    first: Depends<FormSelection>,
    body: Form<TokenForm>,
    fresh: Depends<FormSelection, NoCache>,
) -> Json<(Vec<String>, Option<u32>, String)> {
    let first = first.into_inner().0;
    assert_eq!(first, fresh.into_inner().0);
    assert_eq!(first.2, body.0.token);
    Json(first)
}

#[post("/named-form-only")]
async fn named_form_only(form: Depends<FormSelection>) -> Json<(Vec<String>, Option<u32>, String)> {
    Json(form.into_inner().0)
}

#[test]
fn named_form_provider_fields_reuse_repeated_values_and_publish_requiredness_and_errors() {
    for custom in [false, true] {
        let mut builder = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(named_form_provider_route())
            .route_entry(named_form_only_route());
        if custom {
            builder = builder.exception_handler::<FormExtractError, _>(|_, _| {
                Response::with_status(StatusCode::CONFLICT)
            });
        }
        let app = builder.build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let operation = &spec["paths"]["/named-form-only"]["post"];
        assert_eq!(operation["responses"].get("422").is_some(), !custom);
        assert_eq!(operation["requestBody"]["required"], true);
        let schema =
            &operation["requestBody"]["content"]["application/x-www-form-urlencoded"]["schema"];
        let tags = field_contracts(schema, "tag");
        assert_eq!(tags[0]["properties"]["tag"]["type"], "array");
        assert_eq!(tags[0]["required"], json!(["tag"]));
        let page = field_contracts(schema, "page");
        assert_eq!(page[0]["properties"]["page"]["type"], "integer");
        assert!(page[0]["properties"]["page"].get("anyOf").is_none());
        assert!(page[0]["required"].as_array().is_none_or(Vec::is_empty));
        let client = TestClient::new(app);
        for path in ["/named-form-provider", "/named-form-only"] {
            let response = client
                .post(path)
                .header("content-type", "application/x-www-form-urlencoded")
                .body_str("tag=one&tag[]=two&tag=space+%2Bplus&token=shared&page=3")
                .send();
            assert_eq!(
                response
                    .json::<(Vec<String>, Option<u32>, String)>()
                    .unwrap(),
                (
                    vec!["one".into(), "two".into(), "space +plus".into()],
                    Some(3),
                    "shared".into()
                )
            );
        }
        let absent_page = client
            .post("/named-form-only")
            .header("content-type", "application/x-www-form-urlencoded")
            .body_str("tag=one&token=shared")
            .send();
        assert_eq!(
            absent_page
                .json::<(Vec<String>, Option<u32>, String)>()
                .unwrap()
                .1,
            None
        );
        let invalid = client
            .post("/named-form-only")
            .header("content-type", "application/x-www-form-urlencoded")
            .body_str("tag=one&token=shared&page=bad")
            .send();
        assert_eq!(invalid.status_code(), if custom { 409 } else { 422 });
        if !custom {
            assert_eq!(
                invalid.json::<Value>().unwrap()["detail"][0]["loc"],
                json!(["body", "page"])
            );
        }
    }
}

static FORM_RELEASES: AtomicUsize = AtomicUsize::new(0);

#[depends(provider = FormLease, cleanup)]
fn form_lease(#[form] lease: u32) -> Result<(u32, CleanupFn), FormExtractError> {
    let cleanup: CleanupFn = Box::new(|| {
        Box::pin(async {
            FORM_RELEASES.fetch_add(1, Ordering::SeqCst);
        })
    });
    Ok((lease, cleanup))
}

#[post("/named-form-lease")]
async fn named_form_lease(lease: DependsCleanup<FormLease, FunctionScope>) -> Json<u32> {
    Json(lease.into_inner().0)
}

#[test]
fn named_form_cleanup_providers_release_successful_acquisitions_only() {
    let client = TestClient::new(App::builder().route_entry(named_form_lease_route()).build());
    let before = FORM_RELEASES.load(Ordering::SeqCst);
    assert_eq!(
        client
            .post("/named-form-lease")
            .header("content-type", "application/x-www-form-urlencoded")
            .body_str("lease=11")
            .send()
            .json::<u32>()
            .unwrap(),
        11
    );
    assert_eq!(FORM_RELEASES.load(Ordering::SeqCst), before + 1);
    assert_eq!(
        client
            .post("/named-form-lease")
            .header("content-type", "application/x-www-form-urlencoded")
            .body_str("lease=invalid")
            .send()
            .status_code(),
        422
    );
    assert_eq!(FORM_RELEASES.load(Ordering::SeqCst), before + 1);
}

#[derive(Clone, Deserialize)]
struct DeserializeOnly {
    value: u32,
}

#[depends(provider = OpaqueFields)]
fn opaque_fields(
    #[body] input: DeserializeOnly,
    #[body] extra: u32,
) -> Result<u32, JsonInputError> {
    Ok(input.value + extra)
}

#[depends(provider = GenericField)]
fn generic_field<T>(#[body(embed)] value: T) -> Result<T, JsonInputError>
where
    T: serde::de::DeserializeOwned + Clone + Send + Sync + 'static,
{
    Ok(value)
}

#[derive(Deserialize)]
#[serde(transparent)]
struct DeserializeOnlyForm(u32);

#[depends(provider = OpaqueForm)]
fn opaque_form(#[form] code: DeserializeOnlyForm) -> Result<u32, FormExtractError> {
    Ok(code.0)
}

#[post("/opaque-fields")]
async fn opaque_fields_route_handler(value: Depends<OpaqueFields>) -> Json<u32> {
    Json(value.into_inner().0)
}

#[post("/generic-field")]
async fn generic_field_route_handler(value: Depends<GenericField<DeserializeOnly>>) -> Json<u32> {
    Json(value.into_inner().0.value)
}

#[post("/opaque-form")]
async fn opaque_form_route_handler(value: Depends<OpaqueForm>) -> Json<u32> {
    Json(value.into_inner().0)
}

#[test]
fn named_provider_schema_fallback_keeps_deserialize_only_and_generic_inputs_usable() {
    assert_eq!(
        generic_field(DeserializeOnly { value: 9 }).unwrap().value,
        9
    );
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(opaque_fields_route_handler_route())
        .route_entry(generic_field_route_handler_route())
        .route_entry(opaque_form_route_handler_route())
        .build();
    let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    for (path, media, field) in [
        ("/opaque-fields", "application/json", "input"),
        ("/generic-field", "application/json", "value"),
        ("/opaque-form", "application/x-www-form-urlencoded", "code"),
    ] {
        let body = &spec["paths"][path]["post"]["requestBody"];
        assert_eq!(body["required"], true);
        let fields = field_contracts(&body["content"][media]["schema"], field);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0]["properties"][field], true);
        assert_eq!(fields[0]["required"], json!([field]));
    }
    let client = TestClient::new(app);
    assert_eq!(
        client
            .post("/opaque-fields")
            .json(&json!({"input":{"value":4},"extra":3}))
            .send()
            .json::<u32>()
            .unwrap(),
        7
    );
    assert_eq!(
        client
            .post("/generic-field")
            .json(&json!({"value":{"value":11}}))
            .send()
            .json::<u32>()
            .unwrap(),
        11
    );
    assert_eq!(
        client
            .post("/opaque-form")
            .header("content-type", "application/x-www-form-urlencoded")
            .body_str("code=13")
            .send()
            .json::<u32>()
            .unwrap(),
        13
    );
}
