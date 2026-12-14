//! Verify independently instantiated model schemas in the served specification.
#![allow(clippy::unused_async)]

use fastapi_rust::OpenApiExt;
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use serde_json::{Value, json};

mod serde_field_aliases {
    use super::*;

    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct AliasedProfile {
        id: u32,
        #[serde(
            rename(serialize = "displayName", deserialize = "display_name"),
            alias = "name",
            alias = "legacyName"
        )]
        display_name: String,
        #[serde(default, alias = "enabled")]
        active: bool,
        #[serde(alias = "nickname")]
        note: Option<String>,
    }

    #[post("/field-aliases/json")]
    async fn json_profile(profile: Json<AliasedProfile>) -> Json<AliasedProfile> {
        profile
    }

    #[get("/field-aliases/query")]
    async fn query_profile(profile: Query<AliasedProfile>) -> Json<AliasedProfile> {
        Json(profile.0)
    }

    #[post("/field-aliases/form")]
    async fn form_profile(profile: Form<AliasedProfile>) -> Json<AliasedProfile> {
        Json(profile.0)
    }

    #[post("/field-aliases/multipart")]
    async fn multipart_profile(
        profile: Form<AliasedProfile>,
        attachment: Option<UploadFile>,
    ) -> Json<Value> {
        Json(json!({"profile": profile.0, "uploaded": attachment.is_some()}))
    }

    fn app() -> App {
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .routes(fastapi_rust::routes![
                json_profile,
                query_profile,
                form_profile,
                multipart_profile,
            ])
            .build()
    }

    fn resolve<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
        schema.get("$ref").map_or(schema, |reference| {
            spec.pointer(reference.as_str().unwrap().strip_prefix('#').unwrap())
                .unwrap()
        })
    }

    fn body_schema<'a>(spec: &'a Value, path: &str, media: &str) -> &'a Value {
        resolve(
            spec,
            &spec["paths"][path]["post"]["requestBody"]["content"][media]["schema"],
        )
    }

    #[test]
    fn field_aliases_match_served_json_contracts_and_canonical_responses() {
        let application = app();
        let exported = serde_json::to_value(application.openapi()).unwrap();
        let client = TestClient::new(application);
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(spec, exported);

        let input = body_schema(&spec, "/field-aliases/json", "application/json");
        assert_eq!(
            input,
            &serde_json::to_value(AliasedProfile::input_schema()).unwrap()
        );
        let operation = &spec["paths"]["/field-aliases/json"]["post"];
        let output = resolve(
            &spec,
            &operation["responses"]["200"]["content"]["application/json"]["schema"],
        );
        assert_eq!(
            output,
            &serde_json::to_value(AliasedProfile::output_schema()).unwrap()
        );
        assert_ne!(input, output);
        assert_eq!(input["additionalProperties"], false);
        assert_eq!(input["required"], json!(["id"]));
        assert!(input["allOf"].is_array());
        for name in ["display_name", "name", "legacyName"] {
            assert_eq!(input["properties"][name]["type"], "string");
            assert!(output["properties"].get(name).is_none());
        }
        assert_eq!(output["properties"]["displayName"]["type"], "string");

        for name in ["display_name", "name", "legacyName"] {
            let response = client
                .post("/field-aliases/json")
                .json(&json!({"id": 7, (name): "Ada", "enabled": true, "nickname": "A"}))
                .send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.json::<Value>().unwrap(),
                json!({"id": 7, "displayName": "Ada", "active": true, "note": "A"})
            );
        }
        for body in [
            json!({"id": 7}),
            json!({"id": 7, "name": "Ada", "display_name": "Ada"}),
            json!({"id": 7, "name": "Ada", "legacyName": "Ada"}),
            json!({"id": 7, "name": "Ada", "active": false, "enabled": false}),
            json!({"id": 7, "name": "Ada", "note": null, "nickname": null}),
            json!({"id": 7, "name": "Ada", "unknown": true}),
        ] {
            assert_eq!(
                client
                    .post("/field-aliases/json")
                    .json(&body)
                    .send()
                    .status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body}"
            );
        }
    }

    #[test]
    fn field_aliases_survive_query_and_urlencoded_form_registration() {
        let client = TestClient::new(app());
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let parameters = spec["paths"]["/field-aliases/query"]["get"]["parameters"]
            .as_array()
            .unwrap();
        for name in [
            "id",
            "display_name",
            "name",
            "legacyName",
            "active",
            "enabled",
            "note",
            "nickname",
        ] {
            let parameter = parameters
                .iter()
                .find(|value| value["name"] == name)
                .unwrap();
            assert_eq!(parameter["in"], "query");
            assert_eq!(parameter["required"], name == "id");
        }
        let form = body_schema(
            &spec,
            "/field-aliases/form",
            "application/x-www-form-urlencoded",
        );
        assert_eq!(
            form,
            body_schema(&spec, "/field-aliases/json", "application/json")
        );
        for name in ["display_name", "name", "legacyName"] {
            let encoded = format!("id=7&{name}=Ada&enabled=true&nickname=A");
            let query = client
                .get(&format!("/field-aliases/query?{encoded}"))
                .send();
            let form = client
                .post("/field-aliases/form")
                .header_str("content-type", "application/x-www-form-urlencoded")
                .body_str(&encoded)
                .send();
            for response in [query, form] {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.json::<Value>().unwrap(),
                    json!({"id": 7, "displayName": "Ada", "active": true, "note": "A"})
                );
            }
        }
        for encoded in [
            "id=7",
            "id=7&name=A&legacyName=A",
            "id=7&name=A&active=false&enabled=false",
        ] {
            let query = client
                .get(&format!("/field-aliases/query?{encoded}"))
                .send();
            let form = client
                .post("/field-aliases/form")
                .header_str("content-type", "application/x-www-form-urlencoded")
                .body_str(encoded)
                .send();
            for response in [query, form] {
                assert_eq!(
                    response.status(),
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{encoded}"
                );
            }
        }
    }

    #[test]
    fn field_alias_constraints_are_preserved_when_multipart_files_are_added() {
        let client = TestClient::new(app());
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let multipart = body_schema(&spec, "/field-aliases/multipart", "multipart/form-data");
        let model = body_schema(&spec, "/field-aliases/json", "application/json");
        assert_eq!(multipart["allOf"], model["allOf"]);
        assert_eq!(multipart["required"], model["required"]);
        assert_eq!(multipart["properties"]["attachment"]["format"], "binary");
        assert_eq!(multipart["properties"]["legacyName"]["type"], "string");
        assert_eq!(multipart["additionalProperties"], false);

        let response = client
            .post("/field-aliases/multipart")
            .header_str("content-type", "multipart/form-data; boundary=alias-fields")
            .body_str(concat!(
                "--alias-fields\r\nContent-Disposition: form-data; name=\"id\"\r\n\r\n7\r\n",
                "--alias-fields\r\nContent-Disposition: form-data; name=\"legacyName\"\r\n\r\nAda\r\n",
                "--alias-fields\r\nContent-Disposition: form-data; name=\"attachment\"; filename=\"profile.txt\"\r\n\r\nprofile\r\n",
                "--alias-fields--\r\n",
            ))
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({
                "profile": {"id": 7, "displayName": "Ada", "active": false, "note": null},
                "uploaded": true,
            })
        );
    }
}

mod nullable_alias_validation {
    use super::*;
    use fastapi_rust::OpenApiConfig;
    use std::option::Option as MaybeValue;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type Maybe<T> = MaybeValue<T>;

    #[derive(JsonSchema, Serialize, Deserialize, Validate)]
    #[serde(rename_all = "camelCase")]
    struct NullableProfile {
        #[validate(length(min = 2, max = 6))]
        display_name: Maybe<String>,
        #[validate(email)]
        email: MaybeValue<String>,
        #[validate(range(ge = 1, le = 10), multiple_of = 2)]
        count: Maybe<u64>,
    }

    #[post("/nullable-profile")]
    async fn profile(
        State(calls): State<Arc<AtomicUsize>>,
        input: Valid<Json<NullableProfile>>,
    ) -> ValidatedResponse<NullableProfile> {
        calls.fetch_add(1, Ordering::SeqCst);
        ValidatedResponse::new(input.0.0)
    }

    #[get("/invalid-nullable-profile")]
    async fn invalid_profile() -> ValidatedResponse<NullableProfile> {
        ValidatedResponse::new(NullableProfile {
            display_name: Some("x".to_string()),
            email: Some("invalid-private-email".to_string()),
            count: Some(0),
        })
    }

    #[test]
    fn nullable_aliases_keep_served_schema_constraints_and_http_validation_in_agreement() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = App::builder()
            .state(Arc::clone(&calls))
            .openapi(OpenApiConfig::new())
            .route_entry(profile_route())
            .build();
        let exported = serde_json::to_value(app.openapi()).unwrap();
        let client = TestClient::new(app);
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(spec, exported);
        let operation = &spec["paths"]["/nullable-profile"]["post"];
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"],
            json!({"$ref": "#/components/schemas/NullableProfile"})
        );
        assert!(operation["responses"]["422"].is_object());
        let model = &spec["components"]["schemas"]["NullableProfile"];
        assert!(
            model
                .get("required")
                .is_none_or(|required| required.as_array().unwrap().is_empty())
        );
        let fields = &model["properties"];
        assert_eq!(fields["displayName"]["anyOf"][0]["minLength"], 2);
        assert_eq!(fields["displayName"]["anyOf"][0]["maxLength"], 6);
        assert_eq!(fields["email"]["anyOf"][0]["format"], "email");
        assert_eq!(fields["count"]["anyOf"][0]["minimum"], 1);
        assert_eq!(fields["count"]["anyOf"][0]["maximum"], 10);
        assert_eq!(fields["count"]["anyOf"][0]["multipleOf"], 2);
        for name in ["displayName", "email", "count"] {
            assert_eq!(fields[name]["anyOf"][1], json!({"type": "null"}));
        }

        let invalid = client
            .post("/nullable-profile")
            .json(&json!({
                "displayName": "x", "email": "bad", "count": 0
            }))
            .send();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let errors: Value = invalid.json().unwrap();
        let locations: Vec<_> = errors["detail"]
            .as_array()
            .unwrap()
            .iter()
            .map(|error| error["loc"].clone())
            .collect();
        assert_eq!(
            locations,
            vec![
                json!(["body", "displayName"]),
                json!(["body", "email"]),
                json!(["body", "count"])
            ]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        for body in [
            json!({}),
            json!({"displayName": null, "email": null, "count": null}),
            json!({"displayName": "é😀", "email": "ada@example.com", "count": 2}),
        ] {
            assert_eq!(
                client.post("/nullable-profile").json(&body).send().status(),
                StatusCode::OK
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn nullable_alias_constraints_also_reject_invalid_outgoing_models() {
        let client = TestClient::new(App::builder().route_entry(invalid_profile_route()).build());
        let response = client.get("/invalid-nullable-profile").send();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!response.text().contains("invalid-private-email"));
    }
}

mod built_in_pagination {
    use super::*;
    use fastapi_rust::{Page, PaginationConfig, QueryExtractError};

    #[derive(Serialize, JsonSchema)]
    struct Row {
        #[serde(rename(serialize = "rowId"))]
        id: u64,
    }

    #[get("/pages")]
    async fn pages(page: Pagination) -> Json<Page<Row>> {
        Json(Page::new(
            vec![Row { id: page.offset() }],
            13,
            page.page(),
            page.limit(),
        ))
    }

    #[depends(provider = Window)]
    fn window(page: Pagination) -> Result<Pagination, QueryExtractError> {
        Ok(page)
    }

    type Numbers = Result<Json<Page<u64>>, HttpError>;

    #[get("/numbers")]
    async fn numbers(window: Depends<Window>) -> Numbers {
        let page = window.into_inner().0;
        Ok(Json(Page::new(
            vec![page.offset()],
            13,
            page.page(),
            page.per_page(),
        )))
    }

    #[test]
    fn page_schemas_follow_item_types_and_configured_query_bounds() {
        let app = App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(pages_route())
            .route_entry(numbers_route())
            .state(
                PaginationConfig::new()
                    .default_page(2)
                    .default_per_page(4)
                    .max_per_page(6),
            )
            .build();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let client = TestClient::new(app);
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(spec, exported);
        for path in ["/pages", "/numbers"] {
            let op = &spec["paths"][path]["get"];
            let params = op["parameters"].as_array().unwrap();
            assert_eq!(params.len(), 2);
            for (key, default, max) in [("page", 2, u64::MAX), ("per_page", 4, 6)] {
                let param = params.iter().find(|p| p["name"] == key).unwrap();
                assert_eq!(param["in"], "query");
                assert_eq!(param["required"], false);
                assert_eq!(param["schema"]["minimum"], 1);
                assert_eq!(param["schema"]["maximum"], max);
                assert_eq!(param["schema"]["default"], default);
            }
            assert!(op["responses"]["422"].is_object());
            let schema = &op["responses"]["200"]["content"]["application/json"]["schema"];
            let fields = &schema["properties"];
            assert_eq!(schema["required"].as_array().unwrap().len(), 5);
            for name in ["page", "per_page", "total", "total_pages"] {
                assert_eq!(fields[name]["type"], "integer");
            }
            let item = &fields["items"]["items"];
            if path == "/pages" {
                assert_eq!(item["properties"]["rowId"]["type"], "integer");
                assert!(item["properties"].get("id").is_none());
            } else {
                assert_eq!(item["type"], "integer");
            }
            for query in ["page=0", "per_page=7", "per_page=bad"] {
                let url = format!("{path}?{query}");
                assert_eq!(client.get(&url).send().status_code(), 422);
            }
        }
        assert_eq!(
            client.get("/pages").send().json::<Value>().unwrap(),
            json!({"items":[{"rowId":4}], "total":13, "page":2, "per_page":4, "total_pages":4})
        );
        assert_eq!(
            client
                .get("/numbers?page=3&per_page=6")
                .send()
                .json::<Value>()
                .unwrap(),
            json!({"items":[12], "total":13, "page":3, "per_page":6, "total_pages":3})
        );
    }
}

mod request_aliases {
    use super::*;
    use fastapi_rust::HeaderValues;
    use fastapi_rust::core::{CookieName, HeaderName};

    #[derive(Deserialize, JsonSchema)]
    struct Input {
        #[serde(rename = "itemCount")]
        count: u32,
    }

    #[derive(Deserialize, JsonSchema)]
    struct Filters {
        offset: u64,
    }

    struct Revision;
    impl HeaderName for Revision {
        const NAME: &'static str = "X-Revision";
    }

    struct Tenant;
    impl CookieName for Tenant {
        const NAME: &'static str = "tenant";
    }

    type Body<T> = Json<T>;
    type Payload = Body<Input>;
    type Search = Query<Filters>;
    type Revisions = Option<HeaderValues<u32, Revision>>;
    type Account = Cookie<u32, Tenant>;
    type FormBody = Form<Input>;

    #[post("/input-alias")]
    async fn aliased(
        body: Payload,
        filter: Search,
        revisions: Revisions,
        tenant: Account,
    ) -> Json<Value> {
        Json(json!([
            body.0.count,
            filter.offset,
            revisions.map(HeaderValues::into_inner),
            *tenant
        ]))
    }

    #[post("/input-direct")]
    async fn direct(
        body: Json<Input>,
        filter: Query<Filters>,
        revisions: Option<HeaderValues<u32, Revision>>,
        tenant: Cookie<u32, Tenant>,
    ) -> Json<Value> {
        aliased(body, filter, revisions, tenant).await
    }

    #[post("/optional-alias")]
    async fn optional(body: Option<Payload>) -> Json<Option<u32>> {
        Json(body.map(|input| input.0.count))
    }

    #[post("/form-alias")]
    async fn form_alias(body: FormBody) -> Json<u32> {
        Json(body.0.count)
    }

    #[test]
    fn aliased_inputs_keep_their_wire_contracts_and_rejections() {
        let app = App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(aliased_route())
            .route_entry(direct_route())
            .route_entry(optional_route())
            .route_entry(form_alias_route())
            .build();
        let client = TestClient::new(app);
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let alias = &spec["paths"]["/input-alias"]["post"];
        let direct = &spec["paths"]["/input-direct"]["post"];
        assert_eq!(alias["parameters"].as_array().unwrap().len(), 3);
        assert_eq!(alias["parameters"], direct["parameters"]);
        assert_eq!(alias["requestBody"], direct["requestBody"]);
        assert_eq!(alias["requestBody"]["required"], true);
        assert!(alias["responses"]["422"].is_object());
        let optional = &spec["paths"]["/optional-alias"]["post"]["requestBody"];
        assert_eq!(optional["required"], false);
        assert!(optional["content"]["application/json"]["schema"]["anyOf"].is_array());
        let form = &spec["paths"]["/form-alias"]["post"]["requestBody"];
        assert!(form["content"]["application/x-www-form-urlencoded"]["schema"].is_object());
        for path in ["/input-direct?offset=3", "/input-alias?offset=3"] {
            let response = client
                .post(path)
                .header_str("x-revision", "4")
                .header_str("x-revision", "5")
                .cookie("tenant", "7")
                .json(&json!({"itemCount": 2}))
                .send();
            assert_eq!(response.json::<Value>().unwrap(), json!([2, 3, [4, 5], 7]));
        }
        assert_eq!(
            client
                .post("/optional-alias")
                .send()
                .json::<Value>()
                .unwrap(),
            Value::Null
        );
        let invalid = client.post("/optional-alias").json(&json!({})).send();
        assert_eq!(invalid.status_code(), 422);
    }
}

mod response_aliases {
    use super::*;

    #[derive(Serialize, Deserialize, JsonSchema, Validate)]
    struct AliasPayload {
        #[serde(rename(deserialize = "input_name", serialize = "display_name"))]
        #[validate(length(min = 1))]
        name: String,
    }

    impl IntoResponse for AliasPayload {
        fn into_response(self) -> Response {
            Json(self).into_response()
        }
    }

    fn payload() -> AliasPayload {
        AliasPayload {
            name: "visible".into(),
        }
    }

    type JsonReply<T> = Json<T>;
    type Reply<T> = std::result::Result<JsonReply<T>, HttpError>;
    type NestedReply<T> = std::result::Result<Reply<T>, HttpError>;
    type ValidatedReply = Result<ValidatedResponse<AliasPayload>, HttpError>;
    type TextReply = Result<fastapi_rust::Text, HttpError>;
    type ModelReply = Result<Result<AliasPayload, HttpError>, HttpError>;

    #[get("/alias-json")]
    async fn json_alias() -> JsonReply<AliasPayload> {
        Json(payload())
    }

    #[get("/alias-nested")]
    async fn nested_alias() -> NestedReply<AliasPayload> {
        Ok(Ok(Json(payload())))
    }

    #[get("/alias-result/{id}", status_code = 201)]
    async fn result_alias(id: u8) -> Reply<Vec<Option<AliasPayload>>> {
        if id == 0 {
            return Err(HttpError::forbidden());
        }
        Ok(Json(vec![Some(payload()), None]))
    }

    #[get(
        "/alias-explicit/{id}",
        status_code = 202,
        response(202, AliasPayload, "Queued alias"),
        response(409, String, "Alias conflict")
    )]
    async fn explicit_alias(id: u8) -> NestedReply<AliasPayload> {
        if id == 0 {
            return Err(HttpError::forbidden());
        }
        if id == 1 {
            return Ok(Err(HttpError::not_found()));
        }
        Ok(Ok(Json(payload())))
    }

    #[get("/alias-validated/{id}")]
    async fn validated_alias(id: u8) -> ValidatedReply {
        Ok(ValidatedResponse::new(AliasPayload {
            name: if id == 0 {
                String::new()
            } else {
                "valid".into()
            },
        }))
    }

    #[get("/alias-empty", status_code = 204)]
    async fn empty_alias() -> Reply<AliasPayload> {
        Ok(Json(payload()))
    }

    #[get("/alias-text")]
    async fn text_alias() -> TextReply {
        Ok(fastapi_rust::Text::new("plain text"))
    }

    // A custom responder need not acquire a JsonSchema requirement merely
    // because the route factory probes its concrete return type.
    struct CustomReply;

    impl IntoResponse for CustomReply {
        fn openapi_success_response() -> Option<(StatusCode, fastapi_openapi::Response)> {
            Some((
                StatusCode::ACCEPTED,
                fastapi_openapi::Response {
                    description: "Custom response contract".into(),
                    content: std::collections::HashMap::from([(
                        "text/plain".into(),
                        fastapi_openapi::MediaType {
                            schema: Some(fastapi_openapi::Schema::string()),
                            example: Some(json!("custom")),
                        },
                    )]),
                },
            ))
        }

        fn into_response(self) -> Response {
            Response::with_status(StatusCode::ACCEPTED).body_text("custom")
        }
    }

    type CustomAlias = Result<CustomReply, HttpError>;

    #[get("/alias-custom")]
    async fn custom_alias() -> CustomAlias {
        Ok(CustomReply)
    }

    #[get(
        "/alias-custom-declared",
        response(200, AliasPayload, "Declared custom model")
    )]
    async fn custom_model_alias() -> ModelReply {
        Ok(Ok(payload()))
    }

    fn application() -> App {
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(json_alias_route())
            .route_entry(nested_alias_route())
            .route_entry(result_alias_route())
            .route_entry(explicit_alias_route())
            .route_entry(validated_alias_route())
            .route_entry(empty_alias_route())
            .route_entry(text_alias_route())
            .route_entry(custom_alias_route())
            .route_entry(custom_model_alias_route())
            .build()
    }

    #[test]
    fn inferred_alias_schemas_preserve_output_models_and_collection_shapes() {
        let app = application();
        let exported = serde_json::to_value(app.openapi_builder().build()).unwrap();
        let spec: Value = TestClient::new(app)
            .get("/openapi.json")
            .send()
            .json()
            .unwrap();
        assert_eq!(spec, exported);
        let output_ref = json!({"$ref": "#/components/schemas/AliasPayload-Output"});
        for path in ["/alias-json", "/alias-nested", "/alias-validated/{id}"] {
            assert_eq!(
                spec["paths"][path]["get"]["responses"]["200"]["content"]["application/json"]["schema"],
                output_ref,
                "{path}"
            );
        }
        let model = &spec["components"]["schemas"]["AliasPayload-Output"];
        assert_eq!(model["required"], json!(["display_name"]));
        assert_eq!(model["properties"]["display_name"]["type"], "string");
        assert!(model["properties"].get("input_name").is_none());
        let responses = &spec["paths"]["/alias-result/{id}"]["get"]["responses"];
        let collection = &responses["201"]["content"]["application/json"]["schema"];
        assert_eq!(collection["type"], "array");
        assert_eq!(collection["items"]["anyOf"][0], *model);
        assert_eq!(collection["items"]["anyOf"][1]["type"], "null");
        assert!(responses.get("200").is_none());
    }

    #[test]
    fn explicit_and_non_json_contracts_take_precedence_over_alias_inference() {
        let spec = serde_json::to_value(application().openapi_builder().build()).unwrap();
        let explicit = &spec["paths"]["/alias-explicit/{id}"]["get"]["responses"];
        assert_eq!(explicit["202"]["description"], "Queued alias");
        assert_eq!(
            explicit["202"]["content"]["application/json"]["schema"],
            json!({"$ref": "#/components/schemas/AliasPayload-Output"})
        );
        assert_eq!(explicit["409"]["description"], "Alias conflict");
        assert!(explicit.get("200").is_none());
        let empty = &spec["paths"]["/alias-empty"]["get"]["responses"];
        assert!(empty["204"].get("content").is_none());
        assert!(empty.get("200").is_none());
        let text = &spec["paths"]["/alias-text"]["get"]["responses"]["200"]["content"];
        assert_eq!(text["text/plain"]["schema"]["type"], "string");
        assert!(text.get("application/json").is_none());
        let custom = &spec["paths"]["/alias-custom"]["get"]["responses"];
        assert_eq!(custom["202"]["description"], "Custom response contract");
        assert_eq!(custom["202"]["content"]["text/plain"]["example"], "custom");
        assert!(custom.get("200").is_none());
        let model = &spec["paths"]["/alias-custom-declared"]["get"]["responses"]["200"];
        assert_eq!(model["description"], "Declared custom model");
        assert_eq!(
            model["content"]["application/json"]["schema"],
            json!({"$ref": "#/components/schemas/AliasPayload-Output"})
        );
    }

    #[test]
    fn alias_metadata_does_not_change_result_errors_or_response_validation() {
        let client = TestClient::new(application());
        for path in ["/alias-json", "/alias-nested"] {
            let payload = client.get(path).send();
            assert_eq!(payload.status(), StatusCode::OK, "{path}");
            assert_eq!(
                payload.json::<Value>().unwrap(),
                json!({"display_name": "visible"}),
                "{path}"
            );
        }
        let collection = client.get("/alias-result/2").send();
        assert_eq!(collection.status(), StatusCode::CREATED);
        assert_eq!(
            collection.json::<Value>().unwrap(),
            json!([{"display_name": "visible"}, null])
        );
        for (path, status) in [
            ("/alias-result/0", StatusCode::FORBIDDEN),
            ("/alias-explicit/0", StatusCode::FORBIDDEN),
            ("/alias-explicit/1", StatusCode::NOT_FOUND),
            ("/alias-explicit/2", StatusCode::ACCEPTED),
            ("/alias-validated/0", StatusCode::INTERNAL_SERVER_ERROR),
            ("/alias-validated/1", StatusCode::OK),
        ] {
            assert_eq!(client.get(path).send().status(), status, "{path}");
        }
        let empty = client.get("/alias-empty").send();
        assert_eq!(empty.status(), StatusCode::NO_CONTENT);
        assert!(empty.text().is_empty());
        assert_eq!(client.get("/alias-text").send().text(), "plain text");
        let custom = client.get("/alias-custom").send();
        assert_eq!(custom.status(), StatusCode::ACCEPTED);
        assert_eq!(custom.text(), "custom");
        let model = client.get("/alias-custom-declared").send();
        assert_eq!(model.status(), StatusCode::OK);
        assert_eq!(
            model.json::<Value>().unwrap(),
            json!({"display_name": "visible"})
        );
    }
}

mod webhook_contracts {
    use super::*;

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct Delivery {
        invoice: String,
    }

    #[post("/consumer", status_code = 202, summary = "Invoice paid")]
    async fn receive(_delivery: Json<Delivery>, _token: BearerToken) -> Json<String> {
        panic!("a webhook declaration must never be dispatched locally")
    }

    fn builder() -> AppBuilder {
        App::builder()
            .webhook("invoice.paid", receive_route())
            .webhook("internal", receive_route().include_in_schema(false))
    }

    #[test]
    fn typed_webhooks_are_present_in_served_and_offline_documents_only() {
        let offline = builder().build();
        assert_eq!(offline.route_count(), 0);
        let contract = serde_json::to_value(offline.openapi_builder().build()).unwrap();
        let client = TestClient::new(
            builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .build(),
        );
        let served: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(served["webhooks"], contract["webhooks"]);
        let hooks = served["webhooks"].as_object().unwrap();
        assert_eq!(hooks.len(), 1);
        let operation = &hooks["invoice.paid"]["post"];
        assert_eq!(operation["summary"], "Invoice paid");
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/Delivery"
        );
        assert_eq!(
            served["components"]["schemas"]["Delivery"]["properties"]["invoice"]["type"],
            "string"
        );
        assert_eq!(
            operation["responses"]["202"]["content"]["application/json"]["schema"]["type"],
            "string"
        );
        assert!(operation["responses"]["422"].is_object());
        let scheme = operation["security"][0]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap();
        assert_eq!(
            served["components"]["securitySchemes"][scheme]["scheme"],
            "bearer"
        );
        assert!(served["paths"].get("/consumer").is_none());
        for url in ["/consumer", "/invoice.paid"] {
            assert_eq!(client.post(url).send().status(), StatusCode::NOT_FOUND);
        }
    }
}

#[derive(JsonSchema, Serialize, Deserialize, Validate)]
struct ExactRangePayload {
    #[validate(range(ge = 9007199254740993, le = 9007199254740995))]
    sequence: u64,
    #[validate(range(ge = 0, le = 340282366920938463463374607431768211455u128))]
    total: u128,
}

#[post("/exact-ranges")]
async fn exact_ranges(input: Valid<Json<ExactRangePayload>>) -> Json<ExactRangePayload> {
    input.0
}

#[test]
fn exact_numeric_ranges_match_served_schema_validation_and_response_values() {
    let client = TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .route_entry(exact_ranges_route())
            .build(),
    );
    let spec: Value = client.get("/openapi.json").send().json().unwrap();
    let fields = &spec["components"]["schemas"]["ExactRangePayload"]["properties"];
    assert_eq!(fields["sequence"]["minimum"], 9_007_199_254_740_993u64);
    assert_eq!(fields["sequence"]["maximum"], 9_007_199_254_740_995u64);
    assert_eq!(
        fields["total"]["maximum"].to_string(),
        u128::MAX.to_string()
    );

    for sequence in [
        9_007_199_254_740_993u64,
        9_007_199_254_740_994,
        9_007_199_254_740_995,
    ] {
        let payload = json!({"sequence": sequence, "total": u128::MAX});
        let response = client.post("/exact-ranges").json(&payload).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<Value>().unwrap(), payload);
    }
    for (sequence, bound) in [
        (9_007_199_254_740_992u64, "9007199254740993"),
        (9_007_199_254_740_996u64, "9007199254740995"),
    ] {
        let response = client
            .post("/exact-ranges")
            .json(&json!({"sequence": sequence, "total": u128::MAX}))
            .send();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let error: Value = response.json().unwrap();
        assert_eq!(error["detail"][0]["loc"], json!(["body", "sequence"]));
        assert_eq!(error["detail"][0]["input"], sequence);
        assert!(error["detail"][0]["msg"].as_str().unwrap().contains(bound));
    }
}

mod enum_validation {
    use super::*;
    use fastapi_rust::OpenApiConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(JsonSchema, Serialize, Deserialize, Validate)]
    struct CommandContact {
        #[validate(length(min = 3))]
        name: String,
        #[validate(email)]
        email: String,
    }

    #[derive(JsonSchema, Serialize, Deserialize, Validate)]
    #[serde(
        tag = "kind",
        rename_all = "snake_case",
        rename_all_fields = "camelCase"
    )]
    enum Command {
        #[serde(alias = "legacy_create")]
        Create {
            #[validate(length(min = 3))]
            display_name: String,
            #[validate(range(ge = 1, le = 10))]
            quantity: u32,
            #[validate(nested)]
            contacts: Vec<CommandContact>,
        },
        Ping,
    }

    #[derive(JsonSchema, Serialize, Deserialize, Validate)]
    #[serde(tag = "type", content = "payload", rename_all = "snake_case")]
    enum Message {
        Contact(#[validate(nested)] CommandContact),
        Pair(
            #[validate(range(ge = 1))] u32,
            #[validate(range(le = 10))] u32,
        ),
        Ping,
    }

    #[post("/validated-commands")]
    async fn commands(
        State(calls): State<Arc<AtomicUsize>>,
        input: Valid<Json<Command>>,
    ) -> Json<Command> {
        calls.fetch_add(1, Ordering::SeqCst);
        input.0
    }

    #[post("/validated-messages")]
    async fn messages(input: Valid<Json<Message>>) -> ValidatedResponse<Message> {
        ValidatedResponse::new(input.0.0)
    }

    #[get("/invalid-enum-response")]
    async fn invalid_response() -> ValidatedResponse<Message> {
        ValidatedResponse::new(Message::Contact(CommandContact {
            name: "x".to_string(),
            email: "invalid-private-email".to_string(),
        }))
    }

    #[test]
    fn enum_request_constraints_match_the_served_schema_and_prevent_handler_execution() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .openapi(OpenApiConfig::new())
                .route_entry(commands_route())
                .build(),
        );
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let operation = &spec["paths"]["/validated-commands"]["post"];
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"],
            json!({"$ref": "#/components/schemas/Command"})
        );
        assert!(operation["responses"].get("422").is_some());
        let create = spec["components"]["schemas"]["Command"]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|variant| variant["properties"]["kind"]["enum"] == json!(["create"]))
            .unwrap();
        assert_eq!(create["properties"]["displayName"]["minLength"], 3);
        assert_eq!(create["properties"]["quantity"]["minimum"], 1);
        assert_eq!(create["properties"]["quantity"]["maximum"], 10);
        assert_eq!(
            create["properties"]["contacts"]["items"]["properties"]["email"]["format"],
            "email"
        );

        let invalid = client
            .post("/validated-commands")
            .json(&json!({
                "kind": "legacy_create", "displayName": "x", "quantity": 0,
                "contacts": [{"name": "x", "email": "bad"}]
            }))
            .send();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let errors: Value = invalid.json().unwrap();
        assert_eq!(
            errors["detail"]
                .as_array()
                .unwrap()
                .iter()
                .map(|error| error["loc"].clone())
                .collect::<Vec<_>>(),
            vec![
                json!(["body", "displayName"]),
                json!(["body", "quantity"]),
                json!(["body", "contacts", 0, "name"]),
                json!(["body", "contacts", 0, "email"]),
            ]
        );
        assert_eq!(errors["detail"][1]["input"], 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        for payload in [
            json!({"kind": "create", "displayName": "Ada", "quantity": 2, "contacts": [{"name": "Ada", "email": "ada@example.com"}]}),
            json!({"kind": "ping"}),
        ] {
            let response = client.post("/validated-commands").json(&payload).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().unwrap(), payload);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn adjacent_enum_models_validate_requests_and_outgoing_responses() {
        let client = TestClient::new(
            App::builder()
                .route_entry(messages_route())
                .route_entry(invalid_response_route())
                .build(),
        );
        for (payload, expected) in [
            (
                json!({"type": "pair", "payload": [0, 11]}),
                json!([["body", "payload", 0], ["body", "payload", 1]]),
            ),
            (
                json!({"type": "contact", "payload": {"name": "x", "email": "bad"}}),
                json!([["body", "payload", "name"], ["body", "payload", "email"]]),
            ),
        ] {
            let response = client.post("/validated-messages").json(&payload).send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let errors: Value = response.json().unwrap();
            assert_eq!(
                json!(
                    errors["detail"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|error| &error["loc"])
                        .collect::<Vec<_>>()
                ),
                expected
            );
        }
        for payload in [
            json!({"type": "pair", "payload": [1, 10]}),
            json!({"type": "contact", "payload": {"name": "Ada", "email": "ada@example.com"}}),
            json!({"type": "ping"}),
        ] {
            let response = client.post("/validated-messages").json(&payload).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().unwrap(), payload);
        }
        let invalid = client.get("/invalid-enum-response").send();
        assert_eq!(invalid.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!invalid.text().contains("invalid-private-email"));

        let captured = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&captured);
        let custom = TestClient::new(
            App::builder()
                .exception_handler::<fastapi_rust::ResponseValidationError, _>(move |_, error| {
                    recorded.lock().unwrap().push(error);
                    Response::with_status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body_text("invalid enum")
                })
                .route_entry(invalid_response_route())
                .build(),
        );
        assert_eq!(
            custom.get("/invalid-enum-response").send().text(),
            "invalid enum"
        );
        let recorded = captured.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            json!(
                recorded[0]
                    .errors
                    .iter()
                    .map(|error| &error.loc)
                    .collect::<Vec<_>>()
            ),
            json!([
                ["response", "payload", "name"],
                ["response", "payload", "email"]
            ])
        );
    }
}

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
    let count_output = &counts["responses"]["200"]["content"]["application/json"]["schema"];
    let mut expected_count_output = count_schema.clone();
    expected_count_output["required"] = json!(["items", "next"]);
    assert_eq!(*count_output, expected_count_output);
    let product_output = &products["responses"]["200"]["content"]["application/json"]["schema"];
    let mut expected_product_output = product_schema.clone();
    expected_product_output["anyOf"][0]["required"] = json!(["items", "next"]);
    assert_eq!(*product_output, expected_product_output);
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
        json!({"$ref":"#/components/schemas/ConstrainedInput-Output"})
    );
    let output = &spec["components"]["schemas"]["ConstrainedInput-Output"];
    let input_required = spec["components"]["schemas"]["ConstrainedInput"]["required"]
        .as_array()
        .unwrap();
    for field in ["score", "contact"] {
        assert!(!input_required.contains(&json!(field)));
        assert!(
            output["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field))
        );
    }
    let mut expected_output = spec["components"]["schemas"]["ConstrainedInput"].clone();
    expected_output["required"] = json!([
        "displayName",
        "quantity",
        "score",
        "code",
        "contact",
        "tags"
    ]);
    assert_eq!(*output, expected_output);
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
        json!({"$ref": "#/components/schemas/FlatRecord-Output"})
    );
    let output = &spec["components"]["schemas"]["FlatRecord-Output"];
    for field in [
        "label",
        "userId",
        "displayName",
        "version",
        "email",
        "active",
    ] {
        assert!(
            output["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field))
        );
    }
    let schema = &spec["components"]["schemas"]["FlatRecord"];
    let mut expected_output = schema.clone();
    expected_output["required"] = json!([
        "version",
        "label",
        "userId",
        "displayName",
        "email",
        "active"
    ]);
    assert_eq!(*output, expected_output);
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
        let output = &operation["responses"]["200"]["content"]["application/json"]["schema"];
        let mut expected_output = schema.clone();
        expected_output["required"] = json!(["items", "total", "cursor"]);
        assert_eq!(*output, expected_output);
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
        let output = &counts["responses"]["200"]["content"]["application/json"]["schema"];
        let input_identity = count_reference
            .strip_prefix("#/components/schemas/__fastapi_")
            .unwrap();
        let output_reference = format!("#/components/schemas/__fastapi_output__{input_identity}");
        let mut expected_output = count_schema.clone();
        expected_output["required"] = json!(["value", "children", "next"]);
        expected_output["properties"]["children"]["items"]["$ref"] = json!(output_reference);
        expected_output["properties"]["next"]["anyOf"][0]["$ref"] = json!(output_reference);
        assert_eq!(*output, expected_output);
        let definition = served.pointer(&output_reference[1..]).unwrap();
        assert_eq!(*definition, expected_output);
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

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct FlatNode {
        id: u32,
        #[serde(flatten)]
        fields: FlatFields,
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct FlatFields {
        next: Option<Box<FlatNode>>,
    }

    #[post("/recursive-closed-branch")]
    async fn closed_branch(body: Json<ClosedBranch>) -> Json<ClosedBranch> {
        body
    }

    #[post("/recursive-flat-fields")]
    async fn flat_fields(body: Json<FlatFields>) -> Json<FlatFields> {
        body
    }

    #[test]
    fn recursive_composed_models_publish_resolving_contracts_and_validate_requests() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(closed_branch_route())
            .route_entry(flat_fields_route())
            .build();
        let reverse = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(flat_fields_route())
            .route_entry(closed_branch_route())
            .build();
        let exported = serde_json::to_value(app.openapi()).unwrap();
        assert_eq!(exported, serde_json::to_value(reverse.openapi()).unwrap());
        let client = TestClient::new(app);
        let served: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(served, exported);
        assert_references(&served, &served);

        for (path, property) in [
            ("/recursive-closed-branch", "child"),
            ("/recursive-flat-fields", "next"),
        ] {
            let operation = &served["paths"][path]["post"];
            for schema in [
                &operation["requestBody"]["content"]["application/json"]["schema"],
                &operation["responses"]["200"]["content"]["application/json"]["schema"],
            ] {
                let reference = schema["$ref"].as_str().expect("named model component");
                let model = served.pointer(&reference[1..]).unwrap();
                assert!(model["properties"].get(property).is_some());
                if property == "child" {
                    assert_eq!(model["additionalProperties"], false);
                    assert!(model["properties"].get("kind").is_none());
                }
            }
        }

        let body = json!({"child":{"kind":"Branch","child":{"kind":"Leaf"}}});
        let decoded: ClosedBranch = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), body);
        for (path, body) in [
            ("/recursive-closed-branch", body),
            (
                "/recursive-flat-fields",
                json!({"next":{"id":7,"next":null}}),
            ),
        ] {
            let response = client.post(path).json(&body).send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.json::<Value>().unwrap(), body);
        }
        for (path, body) in [
            (
                "/recursive-closed-branch",
                json!({"child":{"kind":"Branch","child":null,"unexpected":true}}),
            ),
            (
                "/recursive-flat-fields",
                json!({"next":{"id":"invalid","next":null}}),
            ),
        ] {
            assert_eq!(
                client.post(path).json(&body).send().status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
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

    fn encode_number<S: serde::Serializer>(
        id: &DatabaseId,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(id.0)
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    struct NormalizedId {
        #[serde(
            deserialize_with = "decimal_string::deserialize",
            serialize_with = "encode_number"
        )]
        #[schema(input_type = String, output_type = u32)]
        id: DatabaseId,
    }

    #[post("/normalized-id")]
    async fn normalize(body: Json<NormalizedId>) -> Json<NormalizedId> {
        body
    }

    #[test]
    fn served_asymmetric_codec_describes_request_and_response_components() {
        let client = TestClient::new(
            App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(normalize_route())
                .build(),
        );
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let op = &spec["paths"]["/normalized-id"]["post"];
        let input = &op["requestBody"]["content"]["application/json"]["schema"]["$ref"];
        let output = &op["responses"]["200"]["content"]["application/json"]["schema"]["$ref"];
        assert_ne!(input, output);
        for (reference, expected) in [(input, "string"), (output, "integer")] {
            let pointer = reference.as_str().unwrap().strip_prefix('#').unwrap();
            let model = spec.pointer(pointer).unwrap();
            assert_eq!(model["properties"]["id"]["type"], expected);
            assert_eq!(model["required"], json!(["id"]));
        }

        let reply = client
            .post("/normalized-id")
            .json(&json!({"id":"42"}))
            .send();
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(reply.json::<Value>().unwrap(), json!({"id":42}));
        assert_eq!(
            client
                .post("/normalized-id")
                .json(&json!({"id":42}))
                .send()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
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

mod directional_models {
    use super::*;

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
    struct DirectionalAccount {
        #[serde(rename(serialize = "displayName", deserialize = "login_name"))]
        display_name: String,
        #[serde(skip_serializing)]
        password: String,
        #[serde(skip_deserializing)]
        server_id: u64,
        #[serde(default)]
        note: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        nickname: Option<String>,
        #[serde(default)]
        children: Vec<DirectionalAccount>,
    }

    #[post("/directional/accounts")]
    async fn account(mut body: Json<DirectionalAccount>) -> Json<DirectionalAccount> {
        assert_eq!(body.0.password, "root-secret");
        // The server assigns this value; incoming values cannot set it.
        body.0.server_id = 42;
        body
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
    struct DirectionalIdentifier {
        account_id: u64,
    }

    #[derive(JsonSchema, Serialize, Deserialize)]
    #[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
    struct DirectionalSearch {
        search_term: String,
    }

    #[get("/directional/accounts/{account_id}")]
    async fn lookup(
        path: Path<DirectionalIdentifier>,
        query: Query<DirectionalSearch>,
    ) -> Json<DirectionalIdentifier> {
        let _search_term = query.0.search_term;
        Json(path.0)
    }

    #[post("/directional/search")]
    async fn search_form(form: Form<DirectionalSearch>) -> Json<DirectionalSearch> {
        Json(form.0)
    }

    fn client() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(account_route())
                .route_entry(lookup_route())
                .route_entry(search_form_route())
                .build(),
        )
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
    fn request_and_response_contracts_match_directional_serde_values() {
        let client = client();
        let doc: Value = client.get("/openapi.json").send().json().unwrap();
        assert_references(&doc, &doc);
        let operation = &doc["paths"]["/directional/accounts"]["post"];
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/DirectionalAccount"
        );
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/DirectionalAccount-Output"
        );
        let input = &doc["components"]["schemas"]["DirectionalAccount"];
        let output = &doc["components"]["schemas"]["DirectionalAccount-Output"];
        assert!(input["properties"].get("password").is_some());
        assert!(input["properties"].get("login_name").is_some());
        assert!(input["properties"].get("server_id").is_none());
        assert_eq!(input["required"], json!(["login_name", "password"]));
        assert!(output["properties"].get("password").is_none());
        assert!(output["properties"].get("login_name").is_none());
        assert_eq!(output["properties"]["displayName"]["type"], "string");
        assert_eq!(output["properties"]["serverId"]["type"], "integer");
        assert_eq!(
            output["required"],
            json!(["displayName", "serverId", "note", "children"])
        );

        let input_child = input["properties"]["children"]["items"]["$ref"]
            .as_str()
            .unwrap();
        let output_child = output["properties"]["children"]["items"]["$ref"]
            .as_str()
            .unwrap();
        assert_ne!(input_child, output_child);
        assert!(
            doc.pointer(&input_child[1..]).unwrap()["properties"]
                .get("password")
                .is_some()
        );
        assert!(
            doc.pointer(&output_child[1..]).unwrap()["properties"]
                .get("password")
                .is_none()
        );

        let response = client
            .post("/directional/accounts")
            .json(&json!({
                "login_name":"Ada",
                "password":"root-secret",
                "server_id":999,
                "children":[{"login_name":"Grace","password":"child-secret"}]
            }))
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({
                "displayName":"Ada", "serverId":42, "note":"",
                "children":[{"displayName":"Grace","serverId":0,"note":"","children":[]}]
            })
        );
        assert!(!response.text().contains("secret"));
        assert_eq!(
            client
                .post("/directional/accounts")
                .json(&json!({"displayName":"Ada","password":"opaque"}))
                .send()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn path_query_and_form_metadata_use_deserialization_names() {
        let client = client();
        let doc: Value = client.get("/openapi.json").send().json().unwrap();
        let operation = &doc["paths"]["/directional/accounts/{account_id}"]["get"];
        let parameters = operation["parameters"].as_array().unwrap();
        let path = parameters.iter().find(|p| p["in"] == "path").unwrap();
        assert_eq!(path["name"], "account_id");
        assert_eq!(path["schema"]["type"], "integer");
        assert_eq!(path["required"], true);
        let query = parameters.iter().find(|p| p["in"] == "query").unwrap();
        assert_eq!(query["name"], "search_term");
        assert_eq!(query["schema"]["type"], "string");
        assert_eq!(query["required"], true);
        assert_eq!(
            client
                .get("/directional/accounts/9?search_term=hello")
                .send()
                .json::<Value>()
                .unwrap(),
            json!({"accountId":9})
        );

        let form = &doc["paths"]["/directional/search"]["post"];
        assert_eq!(
            form["requestBody"]["content"]["application/x-www-form-urlencoded"]["schema"]["$ref"],
            "#/components/schemas/DirectionalSearch"
        );
        assert_eq!(
            form["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/DirectionalSearch-Output"
        );
        assert_eq!(
            doc["components"]["schemas"]["DirectionalSearch"]["required"],
            json!(["search_term"])
        );
        assert_eq!(
            doc["components"]["schemas"]["DirectionalSearch-Output"]["required"],
            json!(["searchTerm"])
        );
        let response = client
            .post("/directional/search")
            .header_str("content-type", "application/x-www-form-urlencoded")
            .body_str("search_term=hello+world")
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({"searchTerm":"hello world"})
        );
    }
}

mod named_query_parameters {
    use super::*;

    struct Limit;
    impl QueryName for Limit {
        const NAME: &'static str = "page-size";
    }

    struct Ids;
    impl QueryName for Ids {
        const NAME: &'static str = "item_id";
    }

    #[get("/named-query")]
    async fn named(
        limit: QueryParam<u16, Limit>,
        ids: Option<QueryParam<Vec<u128>, Ids>>,
    ) -> Json<Value> {
        Json(json!({"limit": *limit, "ids": ids.map(QueryParam::into_inner)}))
    }

    #[derive(Deserialize, JsonSchema, Validate)]
    struct PositiveLimit(#[validate(range(ge = 1))] u16);

    #[derive(Deserialize, JsonSchema, Validate)]
    #[serde(transparent)]
    struct PositiveId {
        #[validate(range(ge = 1))]
        value: u16,
    }

    #[get("/fixed-query")]
    async fn fixed(
        limit: Option<Valid<QueryParam<PositiveLimit, Limit>>>,
        ids: Valid<QueryParam<[PositiveId; 2], Ids>>,
    ) -> Json<Vec<u16>> {
        let mut result: Vec<_> = ids.iter().map(|id| id.value).collect();
        if let Some(limit) = limit {
            result.push(limit.0.into_inner().0);
        }
        Json(result)
    }

    fn client() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(named_route())
                .route_entry(fixed_route())
                .build(),
        )
    }

    #[test]
    fn binds_only_named_keys_and_describes_them_in_openapi() {
        let client = client();
        let response = client
            .get(&format!(
                "/named-query?unrelated=bad&item_id=1&page%2Dsize=2&item_id={}&page-size=7",
                u128::MAX
            ))
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({"limit": 2, "ids": [1, u128::MAX]})
        );
        let absent = client.get("/named-query?page-size=3&extra=8").send();
        assert_eq!(
            absent.json::<Value>().unwrap(),
            json!({"limit": 3, "ids": null})
        );

        let document: Value = client.get("/openapi.json").send().json().unwrap();
        let operation = &document["paths"]["/named-query"]["get"];
        let parameters = operation["parameters"].as_array().unwrap();
        assert_eq!(parameters.len(), 2);
        for (name, kind, required) in [("page-size", "integer", true), ("item_id", "array", false)]
        {
            let parameter = parameters.iter().find(|p| p["name"] == name).unwrap();
            assert_eq!(parameter["in"], "query");
            assert_eq!(parameter["required"], required);
            assert_eq!(parameter["schema"]["type"], kind);
            if kind == "array" {
                assert_eq!(parameter["schema"]["items"]["type"], "integer");
            }
        }
        assert!(operation["responses"]["422"].is_object());
    }

    #[test]
    fn aggregates_missing_required_and_invalid_present_optional_named_values() {
        let response = client()
            .get("/named-query?other=1&item_id=2&item_id=bad")
            .send();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.json::<Value>().unwrap();
        let detail = body["detail"].as_array().unwrap();
        assert_eq!(detail.len(), 2);
        assert_eq!(detail[0]["loc"], json!(["query", "page-size"]));
        assert_eq!(detail[1]["loc"], json!(["query", "item_id"]));
        assert_eq!(detail[1]["input"], "bad");
    }

    #[test]
    fn fixed_arrays_and_validated_scalars_follow_their_query_schemas() {
        let client = client();
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        let params = spec["paths"]["/fixed-query"]["get"]["parameters"]
            .as_array()
            .unwrap();
        let array = &params.iter().find(|p| p["name"] == "item_id").unwrap()["schema"];
        assert_eq!(array["minItems"], 2);
        assert_eq!(array["maxItems"], 2);

        let ok = client.get("/fixed-query?item_id=3&item_id=5").send();
        assert_eq!(ok.json::<Value>().unwrap(), json!([3, 5]));
        for path in [
            "/fixed-query?item_id=1",
            "/fixed-query?item_id=1&item_id=2&item_id=3",
        ] {
            let failed = client.get(path).send();
            assert_eq!(failed.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                failed.json::<Value>().unwrap()["detail"][0]["loc"],
                json!(["query", "item_id"])
            );
        }
        let invalid = client
            .get("/fixed-query?page-size=0&item_id=1&item_id=0")
            .send();
        let detail = invalid.json::<Value>().unwrap();
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(detail["detail"][0]["loc"], json!(["query", "page-size"]));
        assert_eq!(detail["detail"][1]["loc"], json!(["query", "item_id", 1]));
    }
}

mod repeated_headers {
    use super::*;
    use fastapi_rust::core::{CookieName, HeaderName};
    use fastapi_rust::{HeaderValues, HeaderValuesExtractError, OpenApiConfig, OpenApiExt};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Tags;
    impl HeaderName for Tags {
        const NAME: &'static str = "X-Tag";
    }

    struct Session;
    impl CookieName for Session {
        const NAME: &'static str = "session";
    }

    #[get("/repeated-headers")]
    async fn repeated(
        values: HeaderValues<String, Tags>,
        session: Cookie<u32, Session>,
        request: &Request,
    ) -> Json<Value> {
        Json(json!({
            "values": values.into_inner(),
            "scalar": std::str::from_utf8(request.headers().get("x-tag").unwrap()).unwrap(),
            "session": *session,
        }))
    }

    #[get("/optional-repeated-headers")]
    async fn optional(
        values: Option<fastapi_rust::extract::HeaderValues<u32, Tags>>,
        session: Option<Cookie<u32, Session>>,
    ) -> Json<Value> {
        Json(json!({
            "values": values.map(HeaderValues::into_inner),
            "session": session.map(|cookie| *cookie),
        }))
    }

    #[get("/numeric-repeated-headers")]
    async fn numeric(values: HeaderValues<u32, Tags>) -> Json<Vec<u32>> {
        Json(values.into_inner())
    }

    #[derive(Deserialize, JsonSchema)]
    struct Filter {
        limit: u32,
    }

    #[get("/repeated-validation")]
    async fn repeated_validation(
        filter: Query<Filter>,
        values: HeaderValues<u32, Tags>,
        _session: Cookie<u32, Session>,
        calls: State<Arc<AtomicUsize>>,
    ) -> Json<Value> {
        calls.fetch_add(1, Ordering::SeqCst);
        Json(json!({"limit": filter.limit, "values": values.into_inner()}))
    }

    fn app() -> App {
        App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(repeated_route())
            .route_entry(optional_route())
            .route_entry(numeric_route())
            .build()
    }

    #[test]
    fn repeated_header_routes_preserve_values_and_describe_headers_and_cookies() {
        let app = app();
        let exported = serde_json::to_value(app.openapi()).unwrap();
        let client = TestClient::new(app);
        let served: Value = client.get("/openapi.json").send().json().unwrap();
        assert_eq!(served, exported);

        for (path, required, item_type) in [
            ("/repeated-headers", true, "string"),
            ("/optional-repeated-headers", false, "integer"),
        ] {
            let parameters = served["paths"][path]["get"]["parameters"]
                .as_array()
                .unwrap();
            let header = parameters
                .iter()
                .find(|parameter| parameter["in"] == "header")
                .unwrap();
            assert_eq!(header["name"], "X-Tag");
            assert_eq!(header["required"], required);
            assert_eq!(header["schema"]["type"], "array");
            assert_eq!(header["schema"]["items"]["type"], item_type);
            let cookie = parameters
                .iter()
                .find(|parameter| parameter["in"] == "cookie")
                .unwrap();
            assert_eq!(cookie["name"], "session");
            assert_eq!(cookie["required"], required);
            assert_eq!(cookie["schema"]["type"], "integer");
            assert!(served["paths"][path]["get"]["responses"]["422"].is_object());
        }

        let response = client
            .get("/repeated-headers")
            .header_str("X-Tag", "first, second")
            .header_str("x-tag", "")
            .header_str("X-TAG", "last")
            .cookie("session", "17")
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({
                "values": ["first, second", "", "last"],
                "scalar": "last",
                "session": 17,
            })
        );

        let missing_cookie = client
            .get("/repeated-headers")
            .header_str("X-Tag", "one")
            .send();
        assert_eq!(missing_cookie.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            missing_cookie.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["cookie", "session"])
        );
    }

    #[test]
    fn optional_repeated_headers_keep_missing_invalid_and_empty_distinct() {
        let client = TestClient::new(app());
        let absent = client.get("/optional-repeated-headers").send();
        assert_eq!(absent.status(), StatusCode::OK);
        assert_eq!(
            absent.json::<Value>().unwrap(),
            json!({"values": null, "session": null})
        );
        let valid = client
            .get("/optional-repeated-headers")
            .header_str("X-Tag", "7")
            .header_str("x-tag", "8")
            .cookie("session", "9")
            .send();
        assert_eq!(
            valid.json::<Value>().unwrap(),
            json!({"values": [7, 8], "session": 9})
        );

        for invalid in ["bad, value", ""] {
            let response = client
                .get("/optional-repeated-headers")
                .header_str("X-Tag", "7")
                .header_str("x-tag", invalid)
                .send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let error: Value = response.json().unwrap();
            assert_eq!(error["detail"][0]["loc"], json!(["header", "X-Tag", 1]));
            assert_eq!(error["detail"][0]["input"], invalid);
        }
        let invalid_utf8 = client
            .get("/optional-repeated-headers")
            .header_str("X-Tag", "7")
            .header("x-tag", vec![0xff])
            .send();
        assert_eq!(invalid_utf8.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let error: Value = invalid_utf8.json().unwrap();
        assert_eq!(error["detail"][0]["loc"], json!(["header", "X-Tag", 1]));
        assert_eq!(error["detail"][0]["input"], json!([255]));
    }

    #[test]
    fn repeated_header_errors_join_independent_validation_failures_in_order() {
        let calls = Arc::new(AtomicUsize::new(0));
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&calls))
                .route_entry(repeated_validation_route())
                .build(),
        );
        let rejected = client
            .get("/repeated-validation?limit=bad")
            .header_str("X-Tag", "7")
            .header_str("x-tag", "invalid")
            .send();
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let errors: Value = rejected.json().unwrap();
        assert_eq!(
            errors["detail"]
                .as_array()
                .unwrap()
                .iter()
                .map(|error| error["loc"].clone())
                .collect::<Vec<_>>(),
            vec![
                json!(["query", "limit"]),
                json!(["header", "X-Tag", 1]),
                json!(["cookie", "session"]),
            ]
        );
        assert_eq!(errors["detail"][1]["input"], "invalid");
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let accepted = client
            .get("/repeated-validation?limit=3")
            .header_str("X-Tag", "7")
            .header_str("x-tag", "8")
            .cookie("session", "9")
            .send();
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(
            accepted.json::<Value>().unwrap(),
            json!({"limit": 3, "values": [7, 8]})
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn repeated_header_errors_reach_exact_handlers_and_adjust_validation_metadata() {
        let client = TestClient::new(
            App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(numeric_route())
                .exception_handler::<HeaderValuesExtractError, _>(|_, error| {
                    Response::with_status(StatusCode::CONFLICT)
                        .header("content-type", b"application/json".to_vec())
                        .body(fastapi_rust::ResponseBody::Bytes(
                            serde_json::to_vec(&error.into_validation_errors().errors).unwrap(),
                        ))
                })
                .build(),
        );
        let response = client
            .get("/numeric-repeated-headers")
            .header_str("X-Tag", "7")
            .header_str("x-tag", "not-a-number")
            .send();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let errors: Value = response.json().unwrap();
        assert_eq!(errors[0]["loc"], json!(["header", "X-Tag", 1]));
        assert_eq!(errors[0]["input"], "not-a-number");
        let served: Value = client.get("/openapi.json").send().json().unwrap();
        assert!(
            served["paths"]["/numeric-repeated-headers"]["get"]["responses"]
                .get("422")
                .is_none()
        );
    }
}
