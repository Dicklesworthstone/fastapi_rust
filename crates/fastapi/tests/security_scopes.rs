//! Public facade and served OpenAPI coverage for scoped authentication.
//! The fixed token table is a test fixture, not an authentication implementation.

#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{
    OAuth2BearerError, OAuth2PasswordBearerConfig, ResponseBody, StateContainer,
};
use serde_json::{Value, json};

struct ReadOrders;
impl SecurityScopeConfig for ReadOrders {
    const SCOPES: &'static [&'static str] = &["orders:read"];
}

struct AdminOrders;
impl SecurityScopeConfig for AdminOrders {
    const SCOPES: &'static [&'static str] = &["orders:admin"];
}

struct AuditOrders;
impl SecurityScopeConfig for AuditOrders {
    const SCOPES: &'static [&'static str] = &["audit", "orders:read"];
}

#[derive(Debug)]
enum AuthError {
    Credentials(OAuth2BearerError),
    InvalidToken,
    InsufficientScopes(String),
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        match self {
            Self::Credentials(error) => error.into_response(),
            Self::InvalidToken => Response::with_status(StatusCode::UNAUTHORIZED)
                .header("www-authenticate", b"Bearer".to_vec())
                .body(ResponseBody::Bytes(b"invalid token".to_vec())),
            Self::InsufficientScopes(required) => {
                Response::with_status(StatusCode::FORBIDDEN)
                    .header(
                        "www-authenticate",
                        format!("Bearer error=\"insufficient_scope\", scope=\"{required}\"")
                            .into_bytes(),
                    )
                    .body(ResponseBody::Bytes(b"insufficient scopes".to_vec()))
            }
        }
    }
}

#[derive(Clone)]
struct CurrentUser {
    required: Vec<String>,
}

impl FromDependency for CurrentUser {
    type Error = AuthError;

    fn is_missing(error: &Self::Error) -> bool {
        matches!(
            error,
            AuthError::Credentials(error) if OAuth2PasswordBearer::is_missing(error)
        )
    }

    fn security_metadata() -> Option<fastapi_rust::openapi::SecurityMetadata> {
        OAuth2PasswordBearer::security_metadata()
    }

    fn security_metadata_with_state(
        state: &StateContainer,
    ) -> Option<fastapi_rust::openapi::SecurityMetadata> {
        OAuth2PasswordBearer::security_metadata_with_state(state)
    }

    async fn from_dependency(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Self, Self::Error> {
        // Optional credential extraction treats another supported auth scheme
        // as absent while preserving malformed Bearer credential rejections.
        let token = Option::<OAuth2PasswordBearer>::from_request(ctx, req)
            .await
            .map_err(AuthError::Credentials)?
            .ok_or_else(|| AuthError::Credentials(OAuth2BearerError::missing_header()))?;
        let grants: &[&str] = match token.token() {
            "reader-token" => &["orders:read"],
            "admin-token" => &["orders:read", "orders:admin", "audit"],
            "guest-token" => &[],
            _ => return Err(AuthError::InvalidToken),
        };
        let requirements = SecurityScopes::from_request(ctx, req).await.unwrap();
        if requirements
            .scopes
            .iter()
            .any(|scope| !grants.contains(&scope.as_str()))
        {
            return Err(AuthError::InsufficientScopes(requirements.scope_str));
        }
        Ok(Self {
            required: requirements.scopes,
        })
    }
}

#[derive(Clone)]
struct AuditedUser(CurrentUser);

impl FromDependency for AuditedUser {
    type Error = AuthError;

    fn is_missing(error: &Self::Error) -> bool {
        CurrentUser::is_missing(error)
    }

    fn security_metadata() -> Option<fastapi_rust::openapi::SecurityMetadata> {
        Security::<CurrentUser, AuditOrders>::security_metadata()
    }

    fn security_metadata_with_state(
        state: &StateContainer,
    ) -> Option<fastapi_rust::openapi::SecurityMetadata> {
        Security::<CurrentUser, AuditOrders>::security_metadata_with_state(state)
    }

    async fn from_dependency(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Self, Self::Error> {
        let user = Security::<CurrentUser, AuditOrders>::from_request(ctx, req).await?;
        Ok(Self(user.into_inner()))
    }
}

#[get("/orders")]
async fn orders(user: Security<CurrentUser, ReadOrders>) -> Json<Vec<String>> {
    Json(user.into_inner().required)
}

#[get("/admin")]
async fn admin(user: Security<CurrentUser, AdminOrders>) -> Json<Vec<String>> {
    Json(user.into_inner().required)
}

#[get("/read-then-admin")]
async fn read_then_admin(
    read: Security<CurrentUser, ReadOrders>,
    admin: Security<CurrentUser, AdminOrders>,
) -> Json<Value> {
    Json(json!({
        "read": read.into_inner().required,
        "admin": admin.into_inner().required,
    }))
}

#[get("/optional")]
async fn optional(user: Option<Security<CurrentUser, ReadOrders>>) -> Json<Option<Vec<String>>> {
    Json(user.map(|user| user.into_inner().required))
}

#[get("/nested")]
async fn nested(user: Security<AuditedUser, ReadOrders>) -> Json<Vec<String>> {
    Json(user.into_inner().0.required)
}

type Reader = Security<CurrentUser, ReadOrders>;

#[get("/alias")]
async fn alias(user: Reader) -> Json<Vec<String>> {
    Json(user.into_inner().required)
}

#[get("/identity")]
async fn identity(user: Depends<CurrentUser>) -> Json<Vec<String>> {
    Json(user.into_inner().required)
}

fn client() -> TestClient<App> {
    TestClient::new(
        App::builder()
            .openapi(fastapi_rust::OpenApiConfig::new())
            .state(
                OAuth2PasswordBearerConfig::new("/auth/token")
                    .with_scheme_name("Accounts")
                    .with_refresh_url("/auth/refresh")
                    .with_scope("orders:read", "Read orders")
                    .with_scope("orders:admin", "Administer orders")
                    .with_scope("audit", "Audit orders"),
            )
            .route_entry(orders_route())
            .route_entry(admin_route())
            .route_entry(read_then_admin_route())
            .route_entry(optional_route())
            .route_entry(nested_route())
            .route_entry(alias_route())
            .route_entry(identity_route())
            .build(),
    )
}

#[test]
fn typed_security_supplies_required_scopes_and_provider_enforces_grants() {
    let client = client();
    let missing = client.get("/orders").send();
    assert_eq!(missing.status_code(), 401);
    assert_eq!(missing.header_str("www-authenticate"), Some("Bearer"));

    let read = client
        .get("/orders")
        .header("authorization", "Bearer reader-token")
        .send();
    assert_eq!(read.status_code(), 200);
    assert_eq!(read.json::<Vec<String>>().unwrap(), ["orders:read"]);

    let denied = client
        .get("/admin")
        .header("authorization", "Bearer reader-token")
        .send();
    assert_eq!(denied.status_code(), 403);
    assert_eq!(
        denied.header_str("www-authenticate"),
        Some("Bearer error=\"insufficient_scope\", scope=\"orders:admin\"")
    );

    let admin = client
        .get("/admin")
        .header("authorization", "Bearer admin-token")
        .send();
    assert_eq!(admin.status_code(), 200);
    assert_eq!(admin.json::<Vec<String>>().unwrap(), ["orders:admin"]);
}

#[test]
fn cached_read_authorization_cannot_satisfy_later_admin_requirement() {
    let client = client();
    let denied = client
        .get("/read-then-admin")
        .header("authorization", "Bearer reader-token")
        .send();
    assert_eq!(denied.status_code(), 403);

    let accepted = client
        .get("/read-then-admin")
        .header("authorization", "Bearer admin-token")
        .send();
    assert_eq!(accepted.status_code(), 200);
    assert_eq!(
        accepted.json::<Value>().unwrap(),
        json!({"read": ["orders:read"], "admin": ["orders:admin"]})
    );
}

#[test]
fn optional_security_preserves_typed_malformed_and_denied_errors() {
    let client = client();
    for authorization in [None, Some("Basic dXNlcjpwYXNz")] {
        let request = client.get("/optional");
        let response = match authorization {
            Some(value) => request.header("authorization", value).send(),
            None => request.send(),
        };
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.json::<Option<Vec<String>>>().unwrap(), None);
    }

    for authorization in ["Bearer", "Bearer unknown-token"] {
        let rejected = client
            .get("/optional")
            .header("authorization", authorization)
            .send();
        assert_eq!(rejected.status_code(), 401);
    }
    let denied = client
        .get("/optional")
        .header("authorization", "Bearer guest-token")
        .send();
    assert_eq!(denied.status_code(), 403);
    let accepted = client
        .get("/optional")
        .header("authorization", "Bearer reader-token")
        .send();
    assert_eq!(
        accepted.json::<Option<Vec<String>>>().unwrap(),
        Some(vec!["orders:read".to_owned()])
    );
}

#[test]
fn nested_auth_dependencies_receive_combined_requirements_and_aliases_work() {
    let client = client();
    let denied = client
        .get("/nested")
        .header("authorization", "Bearer reader-token")
        .send();
    assert_eq!(denied.status_code(), 403);
    assert_eq!(
        denied.header_str("www-authenticate"),
        Some("Bearer error=\"insufficient_scope\", scope=\"orders:read audit\"")
    );
    let accepted = client
        .get("/nested")
        .header("authorization", "Bearer admin-token")
        .send();
    assert_eq!(accepted.status_code(), 200);
    assert_eq!(
        accepted.json::<Vec<String>>().unwrap(),
        ["orders:read", "audit"]
    );
    let alias = client
        .get("/alias")
        .header("authorization", "Bearer reader-token")
        .send();
    assert_eq!(alias.status_code(), 200);
    assert_eq!(alias.json::<Vec<String>>().unwrap(), ["orders:read"]);
}

#[test]
fn served_openapi_preserves_configured_scheme_and_scoped_operation_contracts() {
    let client = client();
    let document = client
        .get("/openapi.json")
        .send()
        .json::<Value>()
        .expect("served OpenAPI");

    for path in ["/orders", "/alias"] {
        assert_eq!(
            document["paths"][path]["get"]["security"],
            json!([{"Accounts": ["orders:read"]}])
        );
    }
    assert_eq!(
        document["paths"]["/admin"]["get"]["security"],
        json!([{"Accounts": ["orders:admin"]}])
    );
    assert_eq!(
        document["paths"]["/read-then-admin"]["get"]["security"],
        json!([{"Accounts": ["orders:read", "orders:admin"]}])
    );
    assert_eq!(
        document["paths"]["/nested"]["get"]["security"],
        json!([{"Accounts": ["orders:read", "audit"]}])
    );
    assert_eq!(
        document["paths"]["/identity"]["get"]["security"],
        json!([{"Accounts": []}])
    );
    let optional = document["paths"]["/optional"]["get"]["security"]
        .as_array()
        .expect("optional alternatives");
    assert!(optional.contains(&json!({})));
    assert!(optional.contains(&json!({"Accounts": ["orders:read"]})));

    assert_eq!(
        document["components"]["securitySchemes"],
        json!({
            "Accounts": {
                "type": "oauth2",
                "flows": {
                    "password": {
                        "tokenUrl": "/auth/token",
                        "refreshUrl": "/auth/refresh",
                        "scopes": {
                            "orders:read": "Read orders",
                            "orders:admin": "Administer orders",
                            "audit": "Audit orders"
                        }
                    }
                }
            }
        })
    );
}
