//! Consumer coverage for OAuth2 authorization-code and OpenID Connect integration.
//! These fixtures inspect supplied credentials and scope requirements; they do
//! not implement token or provider validation.

#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{
    OAuth2AuthorizationCodeBearerConfig, OpenApiConfig, OpenIdConnectConfig, StateContainer,
};
use serde_json::{Value, json};

type CodeCredential = fastapi_rust::extract::OAuth2AuthorizationCodeBearer;

#[get("/code")]
async fn code(credential: CodeCredential) -> Json<String> {
    Json(credential.into_token())
}

#[get("/optional-code")]
async fn optional_code(credential: Option<OAuth2AuthorizationCodeBearer>) -> Json<Option<String>> {
    Json(credential.map(OAuth2AuthorizationCodeBearer::into_token))
}

#[get("/openid")]
async fn openid(credential: fastapi_rust::extractors::OpenIdConnect) -> Json<String> {
    Json(credential.into_authorization())
}

#[get("/optional-openid")]
async fn optional_openid(credential: Option<OpenIdConnect>) -> Json<Option<String>> {
    Json(credential.map(OpenIdConnect::into_authorization))
}

#[get("/required-code-optional-openid")]
async fn required_code_optional_openid(
    code: OAuth2AuthorizationCodeBearer,
    _openid: Option<OpenIdConnect>,
) -> Json<String> {
    Json(code.into_token())
}

#[derive(Clone)]
struct ScopedCredential<T> {
    credential: T,
    required: Vec<String>,
}

impl<T> FromDependency for ScopedCredential<T>
where
    T: FromRequest + Clone + Send + Sync + 'static,
    T::Error: Send + Sync + 'static,
{
    type Error = T::Error;

    fn is_missing(error: &Self::Error) -> bool {
        T::is_missing(error)
    }

    fn security_metadata_with_state(
        state: &StateContainer,
    ) -> Option<fastapi_rust::openapi::SecurityMetadata> {
        T::security_metadata_with_state(state)
    }

    async fn from_dependency(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let credential = T::from_request(ctx, req).await?;
        Ok(Self {
            credential,
            required: ctx.security_scopes().scopes.clone(),
        })
    }
}

struct ReadOrders;
impl SecurityScopeConfig for ReadOrders {
    const SCOPES: &'static [&'static str] = &["orders:read"];
}

struct IdentityScopes;
impl SecurityScopeConfig for IdentityScopes {
    const SCOPES: &'static [&'static str] = &["openid", "profile"];
}

#[get("/scoped-code")]
async fn scoped_code(value: Security<ScopedCredential<CodeCredential>, ReadOrders>) -> Json<Value> {
    let value = value.into_inner();
    Json(json!({"token": value.credential.into_token(), "required": value.required}))
}

#[get("/scoped-openid")]
async fn scoped_openid(
    value: Security<ScopedCredential<OpenIdConnect>, IdentityScopes>,
) -> Json<Value> {
    let value = value.into_inner();
    Json(
        json!({"authorization": value.credential.into_authorization(), "required": value.required}),
    )
}

fn client() -> TestClient<App> {
    TestClient::new(
        App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(code_route())
            .route_entry(optional_code_route())
            .route_entry(openid_route())
            .route_entry(optional_openid_route())
            .route_entry(required_code_optional_openid_route())
            .route_entry(scoped_code_route())
            .route_entry(scoped_openid_route())
            .state(
                OAuth2AuthorizationCodeBearerConfig::new(
                    "https://id.example/authorize",
                    "https://id.example/token",
                )
                .with_refresh_url("https://id.example/refresh")
                .with_scheme_name("Workforce")
                .with_description("Workforce login")
                .with_scope("orders:read", "Read orders"),
            )
            .state(
                OpenIdConnectConfig::new("https://id.example/.well-known/openid-configuration")
                    .with_scheme_name("CorporateIdentity")
                    .with_description("Company identity"),
            )
            .build(),
    )
}

#[test]
fn authorization_code_routes_enforce_required_and_optional_extraction() {
    let client = client();
    for authorization in [None, Some("Basic dXNlcjpwYXNz")] {
        let request = client.get("/code");
        let response = match authorization {
            Some(header) => request.header("authorization", header).send(),
            None => request.send(),
        };
        assert_eq!(response.status_code(), 401);
        assert_eq!(response.header_str("www-authenticate"), Some("Bearer"));
        let request = client.get("/optional-code");
        let response = match authorization {
            Some(header) => request.header("authorization", header).send(),
            None => request.send(),
        };
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.json::<Option<String>>().unwrap(), None);
    }
    for path in ["/code", "/optional-code", "/required-code-optional-openid"] {
        let response = client
            .get(path)
            .header("authorization", "bearer access-token")
            .send();
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.json::<String>().unwrap(), "access-token");
        let malformed = client.get(path).header("authorization", "Bearer").send();
        assert_eq!(malformed.status_code(), 401);
    }
}

#[test]
fn openid_routes_preserve_complete_headers_and_only_accept_genuine_absence() {
    let client = client();
    let missing = client.get("/openid").send();
    assert_eq!(missing.status_code(), 401);
    assert_eq!(missing.header_str("www-authenticate"), Some("Bearer"));
    let optional = client.get("/optional-openid").send();
    assert_eq!(optional.status_code(), 200);
    assert_eq!(optional.json::<Option<String>>().unwrap(), None);
    for path in ["/openid", "/optional-openid"] {
        for authorization in ["Bearer id-token", "Basic dXNlcjpwYXNz"] {
            let response = client
                .get(path)
                .header("authorization", authorization)
                .send();
            assert_eq!(response.status_code(), 200);
            assert_eq!(response.json::<String>().unwrap(), authorization);
        }
        let empty = client.get(path).header("authorization", "").send();
        assert_eq!(empty.status_code(), 401);
    }
}

#[test]
fn scoped_identity_providers_receive_requirements_and_configured_metadata() {
    let client = client();
    let code = client
        .get("/scoped-code")
        .header("authorization", "Bearer access-token")
        .send();
    assert_eq!(code.status_code(), 200);
    assert_eq!(
        code.json::<Value>().unwrap(),
        json!({"token": "access-token", "required": ["orders:read"]})
    );
    let openid = client
        .get("/scoped-openid")
        .header("authorization", "Bearer id-token")
        .send();
    assert_eq!(openid.status_code(), 200);
    assert_eq!(
        openid.json::<Value>().unwrap(),
        json!({"authorization": "Bearer id-token", "required": ["openid", "profile"]})
    );

    let document = client.get("/openapi.json").send().json::<Value>().unwrap();
    assert_eq!(
        document["paths"]["/scoped-code"]["get"]["security"],
        json!([{"Workforce": ["orders:read"]}])
    );
    assert_eq!(
        document["paths"]["/scoped-openid"]["get"]["security"],
        json!([{"CorporateIdentity": ["openid", "profile"]}])
    );
    assert_eq!(
        document["paths"]["/required-code-optional-openid"]["get"]["security"],
        json!([{"Workforce": []}])
    );
    for (path, scheme) in [
        ("/optional-code", "Workforce"),
        ("/optional-openid", "CorporateIdentity"),
    ] {
        let security = document["paths"][path]["get"]["security"]
            .as_array()
            .unwrap();
        assert!(security.contains(&json!({})));
        assert!(security.contains(&json!({scheme: []})));
    }
    assert_eq!(
        document["components"]["securitySchemes"],
        json!({
            "Workforce": {
                "type": "oauth2", "description": "Workforce login",
                "flows": {"authorizationCode": {
                    "authorizationUrl": "https://id.example/authorize",
                    "tokenUrl": "https://id.example/token",
                    "refreshUrl": "https://id.example/refresh",
                    "scopes": {"orders:read": "Read orders"}
                }}
            },
            "CorporateIdentity": {
                "type": "openIdConnect", "description": "Company identity",
                "openIdConnectUrl": "https://id.example/.well-known/openid-configuration"
            }
        })
    );
}

#[test]
fn identity_extraction_does_not_require_documentation_configuration() {
    let client = TestClient::new(
        App::builder()
            .route_entry(code_route())
            .route_entry(openid_route())
            .build(),
    );
    let code = client
        .get("/code")
        .header("authorization", "Bearer token")
        .send();
    assert_eq!(code.status_code(), 200);
    let openid = client
        .get("/openid")
        .header("authorization", "Bearer token")
        .send();
    assert_eq!(openid.status_code(), 200);
}

#[test]
#[should_panic(expected = "OAuth2AuthorizationCodeBearerConfig::new(authorization_url, token_url)")]
fn authorization_code_documentation_requires_explicit_endpoints() {
    let _app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(code_route())
        .build();
}

#[test]
#[should_panic(expected = "OpenIdConnectConfig::new(discovery_url)")]
fn openid_documentation_requires_explicit_discovery_url() {
    let _app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(openid_route())
        .build();
}
