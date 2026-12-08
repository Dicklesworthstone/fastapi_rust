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

struct LimitKey;

impl fastapi_core::QueryName for LimitKey {
    const NAME: &'static str = "limit";
}

type LimitInput = fastapi_core::QueryParam<u32, LimitKey>;

#[depends(provider = PageSize)]
fn page_size(value: LimitInput) -> Result<u32, fastapi_core::extract::QueryExtractError> {
    Ok(value.into_inner())
}

#[depends(cleanup, provider = PageLease)]
fn page_lease(
    value: Depends<PageSize>,
) -> Result<(u32, Option<CleanupFn>), fastapi_core::extract::QueryExtractError> {
    Ok((value.into_inner().0, None))
}

struct TraceHeader;

impl fastapi_core::HeaderName for TraceHeader {
    const NAME: &'static str = "X-TRACE";
}

#[depends(provider = TraceValues)]
fn trace_values(
    values: Option<fastapi_core::HeaderValues<u32, TraceHeader>>,
) -> Result<Vec<u32>, fastapi_core::extract::HeaderValuesExtractError> {
    Ok(values.map(|v| v.into_inner()).unwrap_or_default())
}

#[get("/pages")]
async fn pages(
    lease: DependsCleanup<PageLease>,
    trace: Depends<TraceValues>,
    #[query(alias = "limit")] same_limit: Option<u32>,
) -> Json<(u32, Vec<u32>)> {
    assert_eq!(same_limit, Some(lease.0.0));
    Json((lease.0.0, trace.into_inner().0))
}

#[test]
fn typed_function_dependencies_advertise_and_enforce_their_transitive_inputs() {
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(pages_route())
        .include_router(
            APIRouter::new()
                .dependency(RouterDependency::from_extractor::<Depends<PageSize>>())
                .get("/inherited", |_, _| std::future::ready("ok")),
        )
        .build();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    let pages = spec["paths"]["/pages"]["get"]["parameters"].as_array().unwrap();
    assert_eq!(pages.len(), 2);
    let limit = pages.iter().find(|p| p["in"] == "query").unwrap();
    assert_eq!(limit["name"], "limit");
    assert_eq!(limit["required"], true);
    assert_eq!(limit["schema"]["type"], "integer");
    let header = pages.iter().find(|p| p["in"] == "header").unwrap();
    assert_eq!(header["name"], "X-TRACE");
    assert_eq!(header["required"], false);
    assert_eq!(header["schema"]["type"], "array");
    assert_eq!(header["schema"]["items"]["type"], "integer");
    let inherited = spec["paths"]["/inherited"]["get"]["parameters"].as_array().unwrap();
    assert_eq!(inherited, &[limit.clone()]);
    let client = TestClient::new(app);
    assert_eq!(client.get("/pages").send().status_code(), 422);
    let response = client.get("/pages?limit=7").header("x-trace", "1").header("X-TRACE", "2").send();
    assert_eq!(response.json::<(u32, Vec<u32>)>().unwrap(), (7, vec![1, 2]));
}

#[depends(provider = SelectedIds)]
fn selected_ids(
    #[query(alias = "id")] ids: Vec<u32>,
) -> Result<Vec<u32>, fastapi_core::QueryExtractError> {
    Ok(ids)
}

#[depends(provider = ProviderScores)]
fn provider_scores(
    #[header] x_score: Option<Vec<u32>>,
) -> Result<Vec<u32>, fastapi_core::HeaderValuesExtractError> {
    Ok(x_score.unwrap_or_default())
}

#[depends(cleanup, provider = ProviderRegion)]
fn provider_region(
    #[cookie(alias = "region")] value: String,
) -> Result<(String, Option<CleanupFn>), fastapi_core::CookieExtractError> {
    Ok((value, None))
}

#[get("/provider-inputs")]
async fn provider_inputs(
    ids: Depends<SelectedIds>,
    scores: Depends<ProviderScores>,
    region: DependsCleanup<ProviderRegion>,
) -> Json<(Vec<u32>, Vec<u32>, String)> {
    Json((ids.into_inner().0, scores.into_inner().0, region.into_inner().0))
}

#[test]
fn plain_provider_arguments_share_route_input_rules_and_metadata() {
    assert_eq!(selected_ids(vec![4]).unwrap(), vec![4]);
    assert_eq!(provider_scores(None).unwrap(), Vec::<u32>::new());
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(provider_inputs_route())
        .build();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    let parameters = spec["paths"]["/provider-inputs"]["get"]["parameters"].as_array().unwrap();
    for (name, location, required, ty) in [
        ("id", "query", true, "array"),
        ("x-score", "header", false, "array"),
        ("region", "cookie", true, "string"),
    ] {
        let p = parameters.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(p["in"], location);
        assert_eq!(p["required"], required);
        assert_eq!(p["schema"]["type"], ty);
    }
    let client = TestClient::new(app);
    let response = client.get("/provider-inputs?id=1&id=3")
        .header("X-Score", "2").header("x-score", "4").cookie("region", "west").send();
    assert_eq!(response.json::<(Vec<u32>, Vec<u32>, String)>().unwrap(),
               (vec![1, 3], vec![2, 4], "west".into()));
    assert_eq!(client.get("/provider-inputs?id=1").cookie("region", "west")
        .header("x-score", "bad").send().status_code(), 422);
    assert_eq!(client.get("/provider-inputs?id=1").send().status_code(), 422);
}
