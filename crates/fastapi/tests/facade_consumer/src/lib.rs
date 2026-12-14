//! Real downstream consumer: renamed facade and Serde, with no component crates.

#![forbid(unsafe_code)]
#![allow(clippy::unused_async, clippy::unnecessary_wraps)]

use web::{Depends, Json, depends, get};

// These names deliberately shadow the old generated crate paths. Caller code
// must keep using these modules while generated framework code bypasses them.
mod fastapi_core {
    pub type Id = u64;

    pub fn label() -> &'static str {
        "caller"
    }

    pub fn valid_name(value: &str) -> Result<(), &'static str> {
        value.starts_with("caller").then_some(()).ok_or("unexpected name")
    }

    #[web::get("/caller-module")]
    pub async fn local() -> &'static str {
        "caller module route"
    }
}

mod serde_json {
    pub fn label() -> &'static str {
        "local"
    }
}

#[derive(
    Debug, codec::Serialize, codec::Deserialize,
    web::JsonSchema, web::Validate, web::ResponseModelAliases,
)]
#[serde(crate = "codec")]
struct Item {
    #[serde(rename = "itemId")]
    #[validate(range(min = 1))]
    id: fastapi_core::Id,
    #[validate(length(min = 1), custom = fastapi_core::valid_name)]
    name: String,
}

#[depends(provider = Multiplier)]
fn multiplier(#[query] scale: Option<u64>) -> Result<u64, web::core::extract::QueryExtractError> {
    Ok(scale.unwrap_or(1))
}

type ItemResponse = Result<Json<Item>, web::HttpError>;

#[get("/items/{id}")]
async fn read(id: u64, multiplier: Depends<Multiplier>) -> ItemResponse {
    Ok(Json(Item {
        id: id * multiplier.into_inner().0,
        name: format!("{}-{}", fastapi_core::label(), serde_json::label()),
    }))
}

#[web::post("/items", status_code = 201)]
async fn create(item: web::Valid<Json<Item>>) -> Json<Item> {
    item.into_inner()
}

/// Build through selective imports and a fully qualified collection macro.
pub fn application() -> web::App {
    web::App::builder()
        .openapi(web::OpenApiConfig::new())
        .routes(web::routes![read, create, fastapi_core::local])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use web::serde_json::{Value, json};

    #[test]
    fn facade_only_handlers_providers_and_caller_modules_work() {
        let client = web::TestClient::new(application());
        let item = client.get("/items/7?scale=3").send().json::<Item>().unwrap();
        assert_eq!(item.id, 21);
        assert_eq!(item.name, "caller-local");
        assert_eq!(client.get("/caller-module").send().text(), "caller module route");
        assert_eq!(client.get("/items/7?scale=bad").send().status_code(), 422);

        let body = json!({"itemId": 8, "name": "caller-created"});
        let response = client.post("/items").json(&body).send();
        assert_eq!(response.status_code(), 201);
        assert_eq!(response.json::<Value>().unwrap(), body);
        for body in [json!({"itemId": 0, "name": "caller-created"}), json!({"itemId": 8, "name": "wrong"})] {
            assert_eq!(client.post("/items").json(&body).send().status_code(), 422);
        }
    }

    #[test]
    fn generated_schemas_and_alias_metadata_use_the_same_dependencies() {
        let client = web::TestClient::new(application());
        let spec = client.get("/openapi.json").send().json::<Value>().unwrap();
        let operation = &spec["paths"]["/items/{id}"]["get"];
        let schema = &operation["responses"]["200"]["content"]["application/json"]["schema"];
        let schema = schema["$ref"].as_str().map_or(schema, |reference| {
            spec.pointer(reference.strip_prefix('#').unwrap()).unwrap()
        });
        assert_eq!(schema["properties"]["itemId"]["type"], "integer");
        assert_eq!(schema["properties"]["itemId"]["minimum"], 1);
        assert_eq!(schema["properties"]["name"]["minLength"], 1);
        assert!(operation["parameters"].as_array().unwrap().iter().any(|parameter| {
            parameter["name"] == "scale" && parameter["in"] == "query"
        }));
        assert!(spec["paths"]["/items"]["post"]["requestBody"].is_object());
        assert_eq!(
            <Item as web::ResponseModelAliases>::response_model_aliases(),
            &[("id", "itemId")],
        );
    }

    #[derive(Clone, codec::Serialize, codec::Deserialize, web::JsonSchema)]
    #[serde(crate = "codec", from = "fastapi_core::Id", into = "fastapi_core::Id")]
    struct Converted(u64);

    impl From<u64> for Converted {
        fn from(value: u64) -> Self { Self(value) }
    }

    impl From<Converted> for u64 {
        fn from(value: Converted) -> Self { value.0 }
    }

    #[test]
    fn user_conversion_paths_encoded_as_strings_are_preserved() {
        let schema = <Converted as web::openapi::JsonSchema>::schema();
        assert_eq!(web::serde_json::to_value(schema).unwrap()["type"], "integer");
        assert_eq!(web::serde_json::to_string(&Converted(23)).unwrap(), "23");
        assert_eq!(web::serde_json::from_str::<Converted>("23").unwrap().0, 23);
    }
}
