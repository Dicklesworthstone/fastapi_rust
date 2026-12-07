//! Function providers share route resolution, overrides and cache with manual providers.
#![allow(clippy::unnecessary_wraps, clippy::unused_async)]
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{OAuth2BearerError, OAuth2PasswordBearerConfig, OpenApiConfig};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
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

type Events = Arc<Mutex<Vec<&'static str>>>;

#[depends(cleanup, provider = RequestLease)]
fn request_lease(
    State(events): State<Events>,
) -> Result<(u32, CleanupFn), fastapi_core::extract::StateExtractError> {
    events.lock().unwrap().push("request acquired");
    Ok((
        5,
        Box::new(move || {
            Box::pin(async move { events.lock().unwrap().push("request released") })
        }),
    ))
}

#[derive(Clone)]
struct LocalLease;

#[depends(cleanup)]
async fn local_lease(
    _request: DependsCleanup<RequestLease>,
    State(events): State<Events>,
) -> Result<(LocalLease, Option<CleanupFn>), fastapi_core::extract::StateExtractError> {
    events.lock().unwrap().push("local acquired");
    let release: CleanupFn = Box::new(move || {
        Box::pin(async move { events.lock().unwrap().push("local released") })
    });
    Ok((LocalLease, Some(release)))
}

#[get("/leases")]
async fn leases(
    _local: DependsCleanup<LocalLease, FunctionScope>,
    request: DependsCleanup<RequestLease>,
    tasks: BackgroundTasks,
    State(events): State<Events>,
) -> Json<u32> {
    events.lock().unwrap().push("handler");
    tasks.add(move || events.lock().unwrap().push("background"));
    Json(request.into_inner().0)
}

#[test]
fn managed_functions_cache_acquisitions_and_release_at_the_selected_lifetime() {
    let events = Events::default();
    let client = TestClient::new(
        App::builder()
            .state(Arc::clone(&events))
            .route_entry(leases_route())
            .build(),
    );
    assert_eq!(client.get("/leases").send().json::<u32>().unwrap(), 5);
    assert_eq!(
        *events.lock().unwrap(),
        [
            "request acquired",
            "local acquired",
            "handler",
            "local released",
            "background",
            "request released",
        ]
    );
}

#[test]
fn a_managed_provider_override_owns_its_teardown_and_shared_cache_entry() {
    let events = Events::default();
    let app = App::builder()
        .state(Arc::clone(&events))
        .route_entry(leases_route())
        .build();
    let log = Arc::clone(&events);
    app.dependency_overrides()
        .insert_with_cleanup::<RequestLease, _, _>(move |_, _| {
            let log = Arc::clone(&log);
            async move {
                log.lock().unwrap().push("override acquired");
                let release: CleanupFn = Box::new(move || {
                    Box::pin(async move { log.lock().unwrap().push("override released") })
                });
                Ok((RequestLease(9), Some(release)))
            }
        });
    let response = TestClient::new(app).get("/leases").send();
    assert_eq!(response.json::<u32>().unwrap(), 9);
    assert_eq!(
        *events.lock().unwrap(),
        [
            "override acquired",
            "local acquired",
            "handler",
            "local released",
            "background",
            "override released",
        ]
    );
}

#[depends(
    cleanup,
    provider = ManagedToken,
    security = OAuth2PasswordBearer,
    is_missing = OAuth2PasswordBearer::is_missing
)]
fn token_lease(
    token: OAuth2PasswordBearer,
) -> Result<(String, Option<CleanupFn>), OAuth2BearerError> {
    Ok((token.into_token(), None))
}

#[get("/optional-token")]
async fn optional_token(token: Option<DependsCleanup<ManagedToken>>) -> Json<Option<String>> {
    Json(token.map(|t| t.into_inner().0))
}

#[test]
fn optional_managed_credentials_keep_missing_error_and_security_metadata() {
    let client = TestClient::new(
        App::builder()
            .state(OAuth2PasswordBearerConfig::new("/token").with_scheme_name("LeaseAuth"))
            .openapi(OpenApiConfig::new())
            .route_entry(optional_token_route())
            .build(),
    );
    let absent = client.get("/optional-token").send();
    assert_eq!(absent.status_code(), 200);
    assert_eq!(absent.json::<Option<String>>().unwrap(), None);
    let malformed = client
        .get("/optional-token")
        .header("authorization", "Bearer")
        .send();
    assert_eq!(malformed.status_code(), 401);
    let supplied = client
        .get("/optional-token")
        .header("authorization", "Bearer ok")
        .send();
    assert_eq!(supplied.json::<String>().unwrap(), "ok");
    let spec: serde_json::Value = client.get("/openapi.json").send().json().unwrap();
    assert!(
        spec["paths"]["/optional-token"]["get"]["security"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({"LeaseAuth": []}))
    );
}
