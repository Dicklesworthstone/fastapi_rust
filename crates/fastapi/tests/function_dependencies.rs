//! Function providers share route resolution, overrides and cache with manual providers.
#![allow(clippy::unnecessary_wraps, clippy::unused_async)]
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{OAuth2BearerError, OAuth2PasswordBearerConfig, OpenApiConfig};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone)]
struct Serial(usize);
static CALLS: AtomicUsize = AtomicUsize::new(0);

#[depends]
fn serial(req: &Request) -> Result<Serial, Infallible> {
    assert_eq!(req.path(), "/serial");
    Ok(Serial(CALLS.fetch_add(1, Ordering::Relaxed)))
}

#[derive(Clone)]
struct Pair(usize, usize);

#[depends]
async fn pair(
    _ctx: &RequestContext,
    left: Depends<Serial>,
    right: Depends<Serial>,
) -> Result<Pair, Infallible> {
    Ok(Pair(left.into_inner().0, right.into_inner().0))
}

#[get("/serial")]
async fn get_serial(value: Depends<Pair>, fresh: Depends<Serial, NoCache>) -> Json<[usize; 3]> {
    let Pair(left, right) = value.into_inner();
    Json([left, right, fresh.into_inner().0])
}

#[test]
fn nested_providers_observe_cache_policy_and_overrides() {
    let app = || App::builder().route_entry(get_serial_route()).build();
    let client = TestClient::new(app());
    for _ in 0..2 {
        let [a, b, c]: [usize; 3] = client.get("/serial").send().json().unwrap();
        assert_eq!(a, b);
        assert_eq!(a + 1, c);
    }
    assert_eq!(CALLS.load(Ordering::Relaxed), 4);
    let overridden = app();
    overridden.override_dependency_value(Serial(11));
    let response = TestClient::new(overridden).get("/serial").send();
    assert_eq!(response.json::<[usize; 3]>().unwrap(), [11, 11, 11]);
    assert_eq!(CALLS.load(Ordering::Relaxed), 4);
}

#[derive(Clone)]
struct Credential(String);

#[depends(security = OAuth2PasswordBearer, is_missing = OAuth2PasswordBearer::is_missing)]
fn credential(token: OAuth2PasswordBearer) -> Result<Credential, OAuth2BearerError> {
    Ok(Credential(token.into_token()))
}

#[get("/credential")]
async fn optional_credential(value: Option<Depends<Credential>>) -> Json<Option<String>> {
    Json(value.map(|credential| credential.into_inner().0))
}

#[test]
fn typed_provider_preserves_errors_and_configured_openapi_scheme() {
    let client = TestClient::new(
        App::builder()
            .state(OAuth2PasswordBearerConfig::new("/issue-token").with_scheme_name("Accounts"))
            .openapi(OpenApiConfig::new())
            .route_entry(optional_credential_route())
            .build(),
    );
    let absent = client.get("/credential").send();
    assert_eq!(absent.status_code(), 200);
    assert_eq!(absent.json::<Option<String>>().unwrap(), None);
    let malformed = client
        .get("/credential")
        .header("authorization", "Bearer")
        .send();
    assert_eq!(malformed.status_code(), 401);
    let supplied = client
        .get("/credential")
        .header("authorization", "Bearer example")
        .send();
    assert_eq!(supplied.json::<String>().unwrap(), "example");
    let spec: serde_json::Value = client.get("/openapi.json").send().json().unwrap();
    assert_eq!(
        spec["components"]["securitySchemes"]["Accounts"]["flows"]["password"]["tokenUrl"],
        "/issue-token"
    );
    assert!(
        spec["paths"]["/credential"]["get"]["security"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({"Accounts": []}))
    );
}

#[derive(Default)]
struct NameCalls {
    primary: AtomicUsize,
    replica: AtomicUsize,
}

#[depends(provider = PrimaryName)]
fn primary_name(
    calls: State<Arc<NameCalls>>,
) -> Result<String, fastapi_core::extract::StateExtractError> {
    let n = calls.primary.fetch_add(1, Ordering::Relaxed);
    Ok(format!("primary-{n}"))
}

#[depends(provider = ReplicaName)]
async fn replica_name(
    calls: State<Arc<NameCalls>>,
) -> Result<String, fastapi_core::extract::StateExtractError> {
    let n = calls.replica.fetch_add(1, Ordering::Relaxed);
    Ok(format!("replica-{n}"))
}

#[get("/names")]
async fn names(
    primary: Depends<PrimaryName>,
    replica: Depends<ReplicaName>,
    cached: Depends<PrimaryName>,
    fresh: Depends<ReplicaName, NoCache>,
) -> Json<[String; 4]> {
    Json([
        primary.into_inner().0,
        replica.into_inner().0,
        cached.into_inner().0,
        fresh.into_inner().0,
    ])
}

#[test]
fn named_providers_share_a_result_type_with_independent_cache_and_overrides() {
    let app = || {
        App::builder()
            .state(Arc::new(NameCalls::default()))
            .route_entry(names_route())
            .build()
    };
    let client = TestClient::new(app());
    let first = client.get("/names").send().json::<[String; 4]>().unwrap();
    assert_eq!(first, ["primary-0", "replica-0", "primary-0", "replica-1"]);
    let second = client.get("/names").send().json::<[String; 4]>().unwrap();
    assert_eq!(second, ["primary-1", "replica-2", "primary-1", "replica-3"]);

    let overridden = app();
    overridden.override_dependency_value(PrimaryName("override".to_owned()));
    let values = TestClient::new(overridden)
        .get("/names")
        .send()
        .json::<[String; 4]>()
        .unwrap();
    assert_eq!(values, ["override", "replica-0", "override", "replica-1"]);
}
