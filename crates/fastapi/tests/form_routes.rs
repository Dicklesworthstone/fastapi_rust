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

#[test]
fn optional_form_routes_preserve_media_validation_and_size_rejections() {
    let client = TestClient::new(App::builder().route_entry(optional_form_route()).build());
    let absent = client.post("/optional-form").send();
    assert_eq!(absent.status(), StatusCode::OK);
    assert_eq!(absent.text(), "");
    let wrong_media = client
        .post("/optional-form")
        .json(&serde_json::json!({"name": "Ada"}))
        .send();
    assert_eq!(wrong_media.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let incomplete = client
        .post("/optional-form")
        .header_str("content-type", "application/x-www-form-urlencoded")
        .body_str("other=value")
        .send();
    assert_eq!(incomplete.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        incomplete.json::<serde_json::Value>().unwrap()["detail"][0]["loc"],
        serde_json::json!(["body", "name"])
    );
    let limited = TestClient::new(
        App::builder()
            .config(AppConfig::new().max_body_size(4))
            .route_entry(optional_form_route())
            .build(),
    );
    let oversized = limited
        .post("/optional-form")
        .header_str("content-type", "application/x-www-form-urlencoded")
        .body_str("name=Ada")
        .send();
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

mod oauth2_password_forms {
    use super::*;
    use serde_json::{Value, json};

    #[post("/oauth2/token")]
    async fn password_form(form: OAuth2PasswordRequestForm) -> Json<Value> {
        Json(json!({
            "username": form.username,
            "password_decoded": form.password == "p+&=word",
            "grant_type": form.grant_type,
            "scopes": form.scopes,
            "client_id": form.client_id,
            "client_secret_decoded": form.client_secret.as_deref() == Some("client+secret"),
        }))
    }

    #[post("/oauth2/token-strict")]
    async fn strict_password_form(
        form: fastapi_rust::OAuth2PasswordRequestFormStrict,
    ) -> Json<Value> {
        Json(json!({
            "username": form.username,
            "grant_type": form.grant_type,
            "scopes": form.scopes,
        }))
    }

    #[post("/oauth2/token-optional")]
    async fn optional_password_form(form: Option<OAuth2PasswordRequestForm>) -> Json<bool> {
        Json(form.is_some())
    }

    fn client() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(password_form_route())
                .route_entry(strict_password_form_route())
                .route_entry(optional_password_form_route())
                .build(),
        )
    }

    #[test]
    fn token_routes_decode_form_credentials_and_scope_strings() {
        let client = client();
        let response = client
            .post("/oauth2/token")
            .header_str("content-type", "application/x-www-form-urlencoded; charset=utf-8")
            .body_str(
                "username=ada%2Blovelace&password=p%2B%26%3Dword&scope=read++write%09admin&client_id=console&client_secret=client%2Bsecret",
            )
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({
                "username": "ada+lovelace",
                "password_decoded": true,
                "grant_type": null,
                "scopes": ["read", "write", "admin"],
                "client_id": "console",
                "client_secret_decoded": true,
            })
        );

        let response = client
            .post("/oauth2/token-strict")
            .header_str("content-type", "application/x-www-form-urlencoded")
            .body_str("grant_type=password&username=ada&password=opaque")
            .send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!({"username":"ada", "grant_type":"password", "scopes":[]})
        );
    }

    #[test]
    fn token_routes_return_field_errors_for_missing_or_invalid_grants() {
        let client = client();
        for (path, body, field) in [
            (
                "/oauth2/token-strict",
                "username=ada&password=opaque",
                "grant_type",
            ),
            (
                "/oauth2/token-strict",
                "grant_type=client_credentials&username=ada&password=opaque",
                "grant_type",
            ),
            (
                "/oauth2/token",
                "grant_type=PASSWORD&username=ada&password=opaque",
                "grant_type",
            ),
            ("/oauth2/token", "password=opaque", "username"),
            ("/oauth2/token", "username=ada", "password"),
        ] {
            let response = client
                .post(path)
                .header_str("content-type", "application/x-www-form-urlencoded")
                .body_str(body)
                .send();
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            let errors = response.json::<Value>().unwrap();
            assert!(
                errors["detail"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|error| error["loc"] == json!(["body", field])),
                "{errors}"
            );
            assert!(!response.text().contains("opaque"));
        }
    }

    #[test]
    fn token_routes_inherit_form_media_limits_and_optional_extraction() {
        let client = client();
        let response = client
            .post("/oauth2/token")
            .json(&json!({"username":"ada","password":"opaque"}))
            .send();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        let response = client.post("/oauth2/token-optional").send();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.json::<bool>().unwrap());
        let response = client
            .post("/oauth2/token-optional")
            .header_str("content-type", "application/x-www-form-urlencoded")
            .body_str("username=ada")
            .send();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let response = client
            .post("/oauth2/token-optional")
            .json(&json!({"username": "ada", "password": "opaque"}))
            .send();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        let limited = TestClient::new(
            App::builder()
                .config(AppConfig::new().max_body_size(8))
                .route_entry(password_form_route())
                .build(),
        );
        let response = limited
            .post("/oauth2/token")
            .header_str("content-type", "application/x-www-form-urlencoded")
            .body_str("username=ada&password=opaque")
            .send();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn token_openapi_describes_wire_fields_and_strict_requiredness() {
        let doc = client()
            .get("/openapi.json")
            .send()
            .json::<Value>()
            .unwrap();
        for (path, name, strict, body_required) in [
            ("/oauth2/token", "OAuth2PasswordRequestForm", false, true),
            (
                "/oauth2/token-strict",
                "OAuth2PasswordRequestFormStrict",
                true,
                true,
            ),
            (
                "/oauth2/token-optional",
                "OAuth2PasswordRequestForm",
                false,
                false,
            ),
        ] {
            let operation = &doc["paths"][path]["post"];
            let body = &operation["requestBody"];
            assert_eq!(body["required"], body_required);
            assert_eq!(body["content"].as_object().unwrap().len(), 1);
            let reference = &body["content"]["application/x-www-form-urlencoded"]["schema"]["$ref"];
            assert_eq!(reference, &json!(format!("#/components/schemas/{name}")));
            let schema = doc
                .pointer(reference.as_str().unwrap().trim_start_matches('#'))
                .unwrap();
            let required = schema["required"].as_array().unwrap();
            assert!(required.contains(&json!("username")));
            assert!(required.contains(&json!("password")));
            assert_eq!(required.contains(&json!("grant_type")), strict);
            assert!(!required.contains(&json!("scope")));
            assert_eq!(schema["properties"]["scope"]["type"], "string");
            assert_eq!(
                schema["properties"]["grant_type"]["enum"],
                json!(["password"])
            );
            assert!(schema["properties"].get("scopes").is_none());
            assert!(operation.get("security").is_none());
            if body_required {
                assert!(operation["responses"].get("422").is_some());
            }
        }
    }
}

mod file_parameters {
    use super::*;
    use serde_json::{Value, json};

    #[post("/attachments")]
    async fn attachments(
        _cx: &Cx,
        document: UploadFile,
        images: Vec<fastapi_rust::UploadFile>,
        preview: Option<UploadFile>,
    ) -> Json<Vec<String>> {
        let describe =
            |file: UploadFile| format!("{}:{}:{}", file.filename, file.size(), file.is_spooled());
        let mut files = vec![describe(document)];
        files.extend(images.into_iter().map(describe));
        files.extend(preview.map(describe));
        Json(files)
    }

    #[post("/optional-files")]
    async fn optional_files(_cx: &Cx, r#type: Option<Vec<UploadFile>>) -> Json<Option<usize>> {
        Json(r#type.map(|files| files.len()))
    }

    fn client() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .state(MultipartConfig::new().max_file_size(8).spool_threshold(2))
                .route_entry(attachments_route())
                .route_entry(optional_files_route())
                .route_entry(upload_route())
                .openapi(fastapi_rust::OpenApiConfig::new())
                .build(),
        )
    }

    fn send(
        client: &TestClient<App>,
        path: &str,
        parts: &[(&str, Option<&str>, &[u8])],
    ) -> fastapi_rust::TestResponse {
        let mut body = Vec::new();
        for &(name, filename, data) in parts {
            body.extend_from_slice(
                format!("--b\r\nContent-Disposition: form-data; name=\"{name}\"").as_bytes(),
            );
            if let Some(filename) = filename {
                body.extend_from_slice(format!("; filename=\"{filename}\"").as_bytes());
            }
            body.extend_from_slice(b"\r\n\r\n");
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(b"--b--\r\n");
        client
            .post(path)
            .header_str("content-type", "multipart/form-data; boundary=b")
            .body(body)
            .send()
    }

    #[post("/binary-form")]
    async fn binary_form(
        #[file(alias = "client-file")] data: Vec<u8>,
        #[file] pages: Option<Vec<Vec<u8>>>,
        #[form(alias = "file-title")] title: String,
    ) -> Json<Value> {
        Json(json!([title, data, pages]))
    }

    #[test]
    fn named_binary_files_preserve_bytes_repetitions_and_absence() {
        let client = TestClient::new(App::builder()
            .state(MultipartConfig::new().spool_threshold(1))
            .route_entry(binary_form_route())
            .openapi(fastapi_rust::OpenApiConfig::new())
            .build());
        let result = send(&client, "/binary-form", &[
            ("file-title", None, b"scan"), ("client-file", Some("old"), b"obsolete"),
            ("pages", Some("a"), &[0, 255]), ("client-file", Some("new"), &[254, 0, 1]),
            ("pages", Some("blank"), b""),
        ]);
        assert_eq!(result.json::<Value>().unwrap(), json!(["scan", [254, 0, 1], [[0, 255], []]]));
        let empty = send(&client, "/binary-form", &[
            ("file-title", None, b"x"), ("client-file", Some("empty"), b""),
        ]);
        assert_eq!(empty.json::<Value>().unwrap(), json!(["x", [], null]));
        let invalid = send(&client, "/binary-form", &[
            ("client-file", None, b"text"), ("pages", Some("p"), b"x"),
            ("pages", None, b"text"), ("file-title", None, b"s"),
        ]);
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let errors = invalid.json::<Value>().unwrap();
        assert_eq!(errors["detail"][0]["loc"], json!(["body", "client-file"]));
        assert_eq!(errors["detail"][1]["loc"], json!(["body", "pages", 1]));
        let spec = client.get("/openapi.json").send().json::<Value>().unwrap();
        let body = &spec["paths"]["/binary-form"]["post"]["requestBody"];
        let fields = &body["content"]["multipart/form-data"]["schema"]["properties"];
        assert_eq!(fields["client-file"]["format"], "binary");
        assert_eq!(fields["pages"]["items"]["format"], "binary");
        assert_eq!(fields["file-title"]["type"], "string");
    }

    #[post("/fields")]
    async fn fields(
        #[form(alias = "display-name")] name: String,
        #[form] copies: u16,
        #[form] tags: Option<Vec<String>>,
    ) -> Json<Value> {
        Json(json!([name, copies, tags]))
    }

    #[post("/upload-fields")]
    async fn upload_fields(
        document: UploadFile,
        #[form(alias = "display-name")] label: String,
        #[form] tags: Option<Vec<u16>>,
    ) -> Json<Value> {
        Json(json!([document.filename, document.size(), label, tags]))
    }

    #[post("/optional-field")]
    async fn optional_field(#[form] note: Option<String>) -> Json<Option<String>> {
        Json(note)
    }

    fn named_form_client() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(fields_route())
                .route_entry(upload_fields_route())
                .route_entry(optional_field_route())
                .build(),
        )
    }

    #[test]
    fn named_form_arguments_use_wire_names_and_aggregate_field_errors() {
        let client = named_form_client();
        let send = |body: &str| client.post("/fields?copies=99")
            .header_str("content-type", "application/x-www-form-urlencoded")
            .body_str(body).send();
        let result = send("display-name=old&copies=3&display-name=caf%C3%A9+menu&tags%5B%5D=z&tags=a");
        assert_eq!(result.json::<Value>().unwrap(), json!(["café menu", 3, ["z", "a"]]));
        let invalid = send("copies=bad");
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let errors = invalid.json::<Value>().unwrap();
        let errors = errors["detail"].as_array().unwrap();
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0]["loc"], json!(["body", "display-name"]));
        assert_eq!(errors[1]["loc"], json!(["body", "copies"]));
        assert_eq!(client.post("/fields").json(&json!({"copies": 2})).send().status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(client.post("/optional-field").send().json::<Value>().unwrap(), Value::Null);
        assert_eq!(client.post("/optional-field").header_str("content-type", "application/x-www-form-urlencoded")
            .body_str("note=").send().json::<String>().unwrap(), "");
    }

    #[test]
    fn named_multipart_text_shares_file_parsing_and_checks_part_kinds() {
        let client = named_form_client();
        let result = send(&client, "/upload-fields", &[
            ("tags", None, b"7"), ("document", Some("a.bin"), &[0, 255]),
            ("display-name", None, b"sample"), ("tags", None, b"3"),
        ]);
        assert_eq!(result.json::<Value>().unwrap(), json!(["a.bin", 2, "sample", [7, 3]]));
        let invalid = send(&client, "/upload-fields", &[
            ("display-name", Some("bad.txt"), b"a"), ("tags", None, b"bad"),
        ]);
        assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let errors = invalid.json::<Value>().unwrap();
        let locations: Vec<_> = errors["detail"].as_array().unwrap().iter()
            .map(|error| error["loc"].clone()).collect();
        assert_eq!(locations, [json!(["body", "document"]), json!(["body", "display-name"]), json!(["body", "tags"])]);
    }

    #[test]
    fn named_form_openapi_matches_the_forwarded_media_type_and_required_arguments() {
        let schema = named_form_client().get("/openapi.json").send().json::<Value>().unwrap();
        for (path, media, required) in [
            ("/fields", "application/x-www-form-urlencoded", vec!["copies", "display-name"]),
            ("/upload-fields", "multipart/form-data", vec!["display-name", "document"]),
        ] {
            let operation = &schema["paths"][path]["post"];
            let body = &operation["requestBody"];
            assert_eq!(body["required"], true);
            assert_eq!(body["content"].as_object().unwrap().len(), 1);
            let object = &body["content"][media]["schema"];
            let mut actual = object["required"].as_array().unwrap().iter()
                .map(|name| name.as_str().unwrap()).collect::<Vec<_>>();
            actual.sort_unstable();
            assert_eq!(actual, required);
            assert_eq!(object["properties"]["display-name"]["type"], "string");
            assert_eq!(object["properties"]["tags"]["type"], "array");
            if media == "multipart/form-data" {
                assert_eq!(object["properties"]["document"]["format"], "binary");
            }
            assert!(operation["responses"]["422"].is_object());
            assert!(operation["parameters"].as_array().is_none_or(Vec::is_empty));
        }
        assert_eq!(schema["paths"]["/optional-field"]["post"]["requestBody"]["required"], false);
    }

    #[test]
    fn named_file_parameters_share_one_form_and_keep_file_order_and_storage() {
        let client = client();
        let response = send(
            &client,
            "/attachments",
            &[
                ("document", Some("old"), b""),
                ("images", Some("two"), b"12"),
                ("unused", None, b"text"),
                ("document", Some("last"), b"1234"),
                ("preview", Some("empty"), b""),
                ("images", Some("binary"), &[0, 255, 1]),
            ],
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!([
                "last:4:true",
                "two:2:false",
                "binary:3:true",
                "empty:0:false"
            ])
        );
        let response = send(
            &client,
            "/attachments",
            &[("document", Some("a"), b"a"), ("images", Some("b"), b"b")],
        );
        assert_eq!(
            response.json::<Value>().unwrap(),
            json!(["a:1:false", "b:1:false"])
        );
    }

    #[test]
    fn file_presence_and_type_failures_identify_the_named_part() {
        let client = client();
        for (parts, location) in [
            (
                vec![("images", Some("img"), b"x".as_slice())],
                json!(["body", "document"]),
            ),
            (
                vec![("document", Some("doc"), b"x")],
                json!(["body", "images"]),
            ),
            (
                vec![
                    ("document", Some("doc"), b"x"),
                    ("images", Some("img"), b"x"),
                    ("images", None, b"x"),
                ],
                json!(["body", "images", 1]),
            ),
            (
                vec![
                    ("document", Some("doc"), b"x"),
                    ("images", Some("img"), b"x"),
                    ("preview", None, b"x"),
                ],
                json!(["body", "preview"]),
            ),
        ] {
            let response = send(&client, "/attachments", &parts);
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                response.json::<Value>().unwrap()["detail"][0]["loc"],
                location
            );
        }
    }

    #[test]
    fn optional_files_preserve_parser_errors_and_transport_limits() {
        let client = client();
        let absent = client.post("/optional-files").send();
        assert_eq!(absent.status(), StatusCode::OK);
        assert!(absent.json::<Value>().unwrap().is_null());
        let present = send(&client, "/optional-files", &[("type", Some("a"), b"")]);
        assert_eq!(present.json::<Value>().unwrap(), json!(1));
        assert_eq!(
            send(
                &client,
                "/optional-files",
                &[("type", Some("a"), b"123456789")]
            )
            .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            client
                .post("/optional-files")
                .header_str("content-type", "multipart/form-data")
                .body_str("broken")
                .send()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post("/optional-files")
                .header_str("content-type", "text/plain")
                .body_str("wrong")
                .send()
                .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    #[test]
    fn served_schema_describes_file_fields_and_raw_forms_as_multipart() {
        let doc: Value = client().get("/openapi.json").send().json().unwrap();
        let operation = &doc["paths"]["/attachments"]["post"];
        let body = &operation["requestBody"];
        let schema = &body["content"]["multipart/form-data"]["schema"];
        assert_eq!(body["required"], true);
        assert_eq!(schema["required"], json!(["document", "images"]));
        for name in ["document", "preview"] {
            assert_eq!(schema["properties"][name]["type"], "string");
            assert_eq!(schema["properties"][name]["format"], "binary");
        }
        assert_eq!(schema["properties"]["images"]["type"], "array");
        assert_eq!(schema["properties"]["images"]["items"]["format"], "binary");
        assert!(operation["responses"]["422"].is_object());
        let optional = &doc["paths"]["/optional-files"]["post"]["requestBody"];
        assert_eq!(optional["required"], false);
        assert_eq!(
            optional["content"]["multipart/form-data"]["schema"]["properties"]["type"]["items"]["format"],
            "binary"
        );
        let raw = &doc["paths"]["/upload"]["post"]["requestBody"];
        assert_eq!(raw["required"], true);
        assert_eq!(
            raw["content"]["multipart/form-data"]["schema"]["type"],
            "object"
        );
    }

    #[derive(Deserialize, JsonSchema, Validate)]
    #[serde(deny_unknown_fields)]
    struct AttachmentMetadata {
        #[serde(rename = "display-name")]
        #[validate(length(min = 2))]
        name: String,
        copies: u16,
        #[serde(default)]
        tags: Vec<String>,
    }

    #[post("/annotated")]
    async fn annotated(
        _cx: &Cx,
        meta: Valid<Form<AttachmentMetadata>>,
        file: UploadFile,
    ) -> Json<Value> {
        Json(json!([meta.name, meta.copies, meta.tags, file.filename]))
    }

    #[post("/file-first")]
    async fn file_first(_cx: &Cx, file: UploadFile, meta: Form<AttachmentMetadata>) -> Json<Value> {
        Json(json!([meta.name, file.size()]))
    }

    fn mixed() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .openapi(fastapi_rust::OpenApiConfig::new())
                .route_entry(annotated_route())
                .route_entry(file_first_route())
                .build(),
        )
    }

    #[test]
    fn multipart_model_and_file_share_the_request_regardless_of_argument_order() {
        let client = mixed();
        let parts: &[(&str, Option<&str>, &[u8])] = &[
            ("copies", None, b"3"),
            ("tags[]", None, b"first"),
            ("file", Some("x"), &[0, 255]),
            ("display-name", None, b"A+%2B"),
            ("tags", None, b"last"),
            ("copies", None, b"12"),
        ];
        let resp = send(&client, "/annotated", parts);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.json::<Value>().unwrap(),
            json!(["A+%2B", 12, ["first", "last"], "x"])
        );
        assert_eq!(
            send(&client, "/file-first", parts).json::<Value>().unwrap(),
            json!(["A+%2B", 2])
        );
        // Omitting the declared text model's fields still runs typed form validation.
        let resp = send(&client, "/file-first", &[("file", Some("x"), b"")]);
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn multipart_text_model_errors_preserve_validation_and_media_semantics() {
        let client = mixed();
        for (name, copies, loc) in [("x", "12", "display-name"), ("valid", "oops", "copies")] {
            let resp = send(
                &client,
                "/annotated",
                &[
                    ("file", Some("x"), b""),
                    ("display-name", None, name.as_bytes()),
                    ("copies", None, copies.as_bytes()),
                ],
            );
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(
                resp.json::<Value>().unwrap()["detail"][0]["loc"],
                json!(["body", loc])
            );
        }
        // File bytes can be arbitrary. Invalid UTF-8 in a text part is a read error.
        assert_eq!(
            send(
                &client,
                "/annotated",
                &[
                    ("file", Some("x"), &[255]),
                    ("display-name", None, &[255]),
                    ("copies", None, b"2")
                ]
            )
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .post("/annotated")
                .header_str("content-type", "application/x-www-form-urlencoded")
                .body_str("copies=2")
                .send()
                .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    #[test]
    fn multipart_openapi_combines_input_properties_and_rejects_ambiguous_names() {
        let doc: Value = mixed().get("/openapi.json").send().json().unwrap();
        let body = &doc["paths"]["/annotated"]["post"]["requestBody"];
        assert_eq!(body["required"], true);
        let schema = &body["content"]["multipart/form-data"]["schema"];
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["display-name"]["type"], "string");
        assert_eq!(schema["properties"]["file"]["format"], "binary");
        assert_eq!(schema["properties"]["copies"]["type"], "integer");
        assert_eq!(schema["properties"]["tags"]["type"], "array");
        let required = schema["required"].as_array().unwrap();
        assert_eq!(required.len(), 3);
        for name in ["display-name", "copies", "file"] {
            assert!(required.contains(&json!(name)));
        }

        #[post("/collision")]
        async fn collision(
            _cx: &Cx,
            _meta: Form<AttachmentMetadata>,
            copies: UploadFile,
        ) -> Json<usize> {
            Json(copies.size())
        }
        assert!(std::panic::catch_unwind(collision_route).is_err());
    }
}

mod dependency_uploads {
    use super::*;
    use fastapi_rust::OpenApiConfig;
    use fastapi_rust::core::{Body, MultipartExtractError, MultipartStream};
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    const BODY: &str = concat!(
        "--b\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\npolicy\r\n",
        "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n",
        "Content-Type: application/octet-stream\r\n\r\noriginal\r\n--b--\r\n",
    );

    #[derive(Clone)]
    struct Examined(usize);

    #[depends]
    async fn examine(mut form: MultipartForm) -> Result<Examined, MultipartExtractError> {
        assert_eq!(form.get_field("title"), Some("policy"));
        let mut file = form
            .take_file("file")
            .ok_or_else(|| MultipartExtractError::BadRequest {
                message: "missing upload".into(),
            })?;
        assert_eq!(file.bytes().unwrap(), b"original");
        let size = file.size();
        file.write(b"modified").await.unwrap();
        file.close().await.unwrap();
        Ok(Examined(size))
    }

    #[derive(Clone)]
    struct CheckedTwice(usize);

    #[depends]
    fn check_twice(
        first: Depends<Examined>,
        fresh: Depends<Examined, NoCache>,
    ) -> Result<CheckedTwice, MultipartExtractError> {
        Ok(CheckedTwice(first.into_inner().0 + fresh.into_inner().0))
    }

    #[post("/provider-upload-first")]
    async fn provider_first(
        policy: Depends<CheckedTwice>,
        #[form] title: String,
        #[file] file: UploadFile,
    ) -> String {
        format!(
            "{title}:{}:{}",
            String::from_utf8(file.into_bytes().unwrap()).unwrap(),
            policy.into_inner().0
        )
    }

    #[post("/handler-upload-first")]
    async fn handler_first(
        #[file] file: UploadFile,
        #[form] title: String,
        policy: Depends<CheckedTwice>,
    ) -> String {
        format!(
            "{title}:{}:{}",
            String::from_utf8(file.into_bytes().unwrap()).unwrap(),
            policy.into_inner().0
        )
    }

    #[post("/provider-upload-only")]
    async fn provider_only(policy: Depends<Examined>) -> String {
        policy.into_inner().0.to_string()
    }

    #[derive(Clone)]
    struct OptionalExamined(bool);

    #[depends]
    fn examine_optional(
        form: Option<MultipartForm>,
    ) -> Result<OptionalExamined, MultipartExtractError> {
        Ok(OptionalExamined(form.is_some()))
    }

    #[post("/provider-upload-optional")]
    async fn optional_provider(policy: Depends<OptionalExamined>) -> Json<bool> {
        Json(policy.into_inner().0)
    }

    #[derive(Clone)]
    struct ProgressivePresence(bool);

    #[depends]
    fn progressive_presence(
        input: Option<MultipartStream>,
    ) -> Result<ProgressivePresence, MultipartExtractError> {
        Ok(ProgressivePresence(input.is_some()))
    }

    #[post("/provider-upload-stream")]
    async fn progressive_provider(policy: Depends<ProgressivePresence>) -> Json<bool> {
        Json(policy.into_inner().0)
    }

    fn app() -> App {
        App::builder()
            .openapi(OpenApiConfig::new())
            .state(MultipartConfig::new().spool_threshold(1))
            .route_entry(provider_first_route())
            .route_entry(handler_first_route())
            .route_entry(provider_only_route())
            .route_entry(optional_provider_route())
            .route_entry(progressive_provider_route())
            .build()
    }

    #[test]
    fn named_uploads_survive_nested_nocache_providers_in_both_orders() {
        for path in ["/provider-upload-first", "/handler-upload-first"] {
            let reads = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&reads);
            let chunks = BODY.as_bytes().chunks(17).map(move |chunk| {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(chunk.to_vec())
            });
            let mut request = Request::new(Method::Post, path);
            request
                .headers_mut()
                .insert("content-type", b"multipart/form-data; boundary=b".to_vec());
            request.set_body(Body::streaming(asupersync::stream::iter(chunks)));
            let application = app();
            let ctx = RequestContext::new(Cx::for_testing(), 1);
            let Poll::Ready(response) = std::pin::pin!(application.handle(&ctx, &mut request))
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("this bounded ready input must finish without waiting");
            };
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let fastapi_core::ResponseBody::Bytes(body) = response.into_parts().2 else {
                panic!("expected response bytes");
            };
            assert_eq!(body, b"policy:original:16", "{path}");
            assert_eq!(reads.load(Ordering::SeqCst), BODY.len().div_ceil(17));
        }
    }

    #[test]
    fn inherited_upload_policy_preserves_handler_files() {
        for global in [false, true] {
            let dependency = || RouterDependency::from_extractor::<Depends<Examined>>();
            let builder = App::builder().state(MultipartConfig::new().spool_threshold(1));
            let application = if global {
                builder
                    .dependency(dependency())
                    .route_entry(handler_first_route())
                    .build()
            } else {
                builder
                    .include_router(
                        APIRouter::new()
                            .dependency(dependency())
                            .route_entry(handler_first_route()),
                    )
                    .build()
            };
            let response = TestClient::new(application)
                .post("/handler-upload-first")
                .header_str("content-type", "multipart/form-data; boundary=b")
                .body_str(BODY)
                .send();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.text(), "policy:original:16");
        }
    }

    #[test]
    fn provider_only_multipart_presence_and_openapi_contracts_remain_exact() {
        let client = TestClient::new(app());
        let document: serde_json::Value = client.get("/openapi.json").send().json().unwrap();
        for (path, required) in [
            ("/provider-upload-only", true),
            ("/provider-upload-optional", false),
            ("/provider-upload-stream", false),
        ] {
            let body = &document["paths"][path]["post"]["requestBody"];
            assert_eq!(body["required"], required, "{path}");
            assert_eq!(
                body["content"]["multipart/form-data"]["schema"]["type"],
                "object"
            );
        }
        assert_eq!(
            client
                .post("/provider-upload-only")
                .header_str("content-type", "multipart/form-data; boundary=b")
                .body_str(BODY)
                .send()
                .text(),
            "8"
        );
        assert_eq!(
            client.post("/provider-upload-only").send().status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        assert!(
            !client
                .post("/provider-upload-optional")
                .send()
                .json::<bool>()
                .unwrap()
        );
        assert!(
            client
                .post("/provider-upload-optional")
                .header_str("content-type", "multipart/form-data; boundary=b")
                .body_str("--b--\r\n")
                .send()
                .json::<bool>()
                .unwrap()
        );
        assert_eq!(
            client
                .post("/provider-upload-optional")
                .header_str("content-type", "multipart/form-data; boundary=b")
                .body_str("--broken")
                .send()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn provider_upload_errors_keep_exact_exception_handler_dispatch() {
        let client = TestClient::new(
            App::builder()
                .route_entry(provider_only_route())
                .exception_handler(|_, _: MultipartExtractError| {
                    Response::with_status(StatusCode::CONFLICT)
                })
                .build(),
        );
        assert_eq!(
            client
                .post("/provider-upload-only")
                .header_str("content-type", "multipart/form-data; boundary=b")
                .body_str("--broken")
                .send()
                .status(),
            StatusCode::CONFLICT
        );
    }
}
