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

#[derive(Deserialize, JsonSchema)]
struct BodyAccount {
    tenant: String,
}

#[derive(Deserialize, JsonSchema)]
struct BodyCommand {
    value: u32,
}

#[depends(provider = BodyTenant)]
fn body_tenant(body: Json<BodyAccount>) -> Result<String, fastapi_core::JsonExtractError> {
    Ok(body.0.tenant)
}

#[depends(provider = RepeatedBodyTenant)]
fn repeated_body_tenant(
    first: Depends<BodyTenant>,
    fresh: Depends<BodyTenant, NoCache>,
) -> Result<[String; 2], fastapi_core::JsonExtractError> {
    Ok([first.into_inner().0, fresh.into_inner().0])
}

#[post("/body-provider-first")]
async fn body_provider_first(
    tenants: Depends<RepeatedBodyTenant>,
    command: Json<BodyCommand>,
) -> Json<([String; 2], u32)> {
    Json((tenants.into_inner().0, command.0.value))
}

#[post("/body-handler-first")]
async fn body_handler_first(
    command: Json<BodyCommand>,
    tenants: Depends<RepeatedBodyTenant>,
) -> Json<([String; 2], u32)> {
    Json((tenants.into_inner().0, command.0.value))
}

#[post("/body-provider-only")]
async fn body_provider_only(tenant: Depends<BodyTenant>) -> Json<String> {
    Json(tenant.into_inner().0)
}

#[post("/body-command")]
async fn body_command(command: Json<BodyCommand>) -> Json<u32> {
    Json(command.0.value)
}

fn input_schema<'a>(
    spec: &'a serde_json::Value,
    schema: &'a serde_json::Value,
) -> &'a serde_json::Value {
    schema["$ref"].as_str().map_or(schema, |reference| {
        spec.pointer(reference.strip_prefix('#').unwrap()).unwrap()
    })
}

fn json_dependency_app() -> App {
    App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(body_provider_first_route())
        .route_entry(body_handler_first_route())
        .route_entry(body_provider_only_route())
        .build()
}

#[test]
fn dependency_body_openapi_retains_every_distinct_consumer_contract() {
    let app = json_dependency_app();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    for path in ["/body-provider-first", "/body-handler-first"] {
        let body = &spec["paths"][path]["post"]["requestBody"];
        assert_eq!(body["required"], true);
        let contracts = body["content"]["application/json"]["schema"]["allOf"]
            .as_array()
            .expect("provider and handler must both constrain the same JSON document");
        assert_eq!(
            contracts.len(),
            2,
            "repeated providers must not duplicate contracts"
        );
        for (field, ty) in [("tenant", "string"), ("value", "integer")] {
            let contract = contracts
                .iter()
                .map(|schema| input_schema(&spec, schema))
                .find(|schema| schema["properties"][field].is_object())
                .unwrap();
            assert_eq!(contract["properties"][field]["type"], ty);
            assert!(
                contract["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(field))
            );
        }
    }
    let provider_body = &spec["paths"]["/body-provider-only"]["post"]["requestBody"];
    assert_eq!(provider_body["required"], true);
    assert!(spec["paths"]["/body-provider-only"]["post"]["responses"]["422"].is_object());
    assert_eq!(
        input_schema(
            &spec,
            &provider_body["content"]["application/json"]["schema"]
        )["properties"]["tenant"]["type"],
        "string"
    );
}

#[test]
fn json_dependencies_and_handler_share_the_body_in_both_extraction_orders() {
    let client = TestClient::new(json_dependency_app());
    for path in ["/body-provider-first", "/body-handler-first"] {
        for (tenant, value) in [("first", 3u32), ("second", 9)] {
            let response = client
                .post(path)
                .json(&serde_json::json!({"tenant": tenant, "value": value}))
                .send();
            assert_eq!(response.status_code(), 200, "{path}");
            assert_eq!(
                response.json::<([String; 2], u32)>().unwrap(),
                ([tenant.to_owned(), tenant.to_owned()], value)
            );
        }
        assert_eq!(
            client
                .post(path)
                .json(&serde_json::json!({"tenant": "t", "value": "bad"}))
                .send()
                .status_code(),
            422
        );
        assert_eq!(
            client
                .post(path)
                .json(&serde_json::json!({"value": 2}))
                .send()
                .status_code(),
            422
        );
    }
    assert_eq!(
        client
            .post("/body-provider-only")
            .json(&serde_json::json!({"tenant": "solo"}))
            .send()
            .json::<String>()
            .unwrap(),
        "solo"
    );
}

#[test]
fn streamed_body_reaches_nested_dependencies_and_handler_after_one_transport_read() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    for path in ["/body-provider-first", "/body-handler-first"] {
        let app = json_dependency_app();
        let bytes = br#"{"tenant":"streamed","value":17}"#;
        let reads = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&reads);
        let chunks = [
            bytes[..8].to_vec(),
            bytes[8..21].to_vec(),
            bytes[21..].to_vec(),
        ]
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
            chunks,
        )));
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let response = match std::pin::pin!(app.handle(&ctx, &mut request))
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(response) => response,
            Poll::Pending => {
                panic!("three ready chunks must finish without waiting for more input")
            }
        };
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let fastapi_core::ResponseBody::Bytes(body) = response.into_parts().2 else {
            panic!("typed JSON must return serialized bytes");
        };
        assert_eq!(
            serde_json::from_slice::<([String; 2], u32)>(&body).unwrap(),
            (["streamed".into(), "streamed".into()], 17)
        );
        assert_eq!(
            reads.load(Ordering::SeqCst),
            3,
            "every source chunk is consumed once"
        );
    }
}

#[test]
fn inherited_body_dependencies_preserve_handler_input_and_publish_both_contracts() {
    for global in [false, true] {
        let dependency = || RouterDependency::from_extractor::<Depends<BodyTenant>>();
        let builder = App::builder().openapi(OpenApiConfig::new());
        let app = if global {
            builder
                .dependency(dependency())
                .route_entry(body_command_route())
                .build()
        } else {
            builder
                .include_router(
                    APIRouter::new()
                        .dependency(dependency())
                        .route_entry(body_command_route()),
                )
                .build()
        };
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let schemas = spec["paths"]["/body-command"]["post"]["requestBody"]
            ["content"]["application/json"]["schema"]["allOf"].as_array().unwrap();
        assert_eq!(schemas.len(), 2);
        let client = TestClient::new(app);
        assert_eq!(
            client
                .post("/body-command")
                .json(&serde_json::json!({"tenant":"global", "value":11}))
                .send()
                .json::<u32>()
                .unwrap(),
            11
        );
        assert_eq!(
            client
                .post("/body-command")
                .json(&serde_json::json!({"value":11}))
                .send()
                .status_code(),
            422
        );
    }
}

#[depends(provider = OptionalBodyTenant)]
fn optional_body_tenant(
    body: Option<Json<BodyAccount>>,
) -> Result<Option<String>, fastapi_core::JsonExtractError> {
    Ok(body.map(|body| body.0.tenant))
}

#[post("/optional-body-provider")]
async fn optional_body_provider(
    first: Depends<OptionalBodyTenant>,
    fresh: Depends<OptionalBodyTenant, NoCache>,
    body: Option<Json<BodyAccount>>,
) -> Json<[Option<String>; 3]> {
    Json([
        first.into_inner().0,
        fresh.into_inner().0,
        body.map(|body| body.0.tenant),
    ])
}

#[test]
fn optional_body_dependencies_share_absence_null_and_present_values_without_hiding_errors() {
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(optional_body_provider_route())
        .build();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    assert_eq!(
        spec["paths"]["/optional-body-provider"]["post"]["requestBody"]["required"],
        false
    );
    assert_eq!(
        spec["paths"]["/optional-body-provider"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"],
        serde_json::json!({"anyOf": [
            {"$ref": "#/components/schemas/BodyAccount"}, {"type": "null"}
        ]}),
        "all optional consumers must accept null without a non-null conjunction"
    );
    let client = TestClient::new(app);
    assert_eq!(
        client
            .post("/optional-body-provider")
            .send()
            .json::<[Option<String>; 3]>()
            .unwrap(),
        [None, None, None]
    );
    assert_eq!(
        client
            .post("/optional-body-provider")
            .json(&serde_json::Value::Null)
            .send()
            .json::<[Option<String>; 3]>()
            .unwrap(),
        [None, None, None]
    );
    assert_eq!(
        client
            .post("/optional-body-provider")
            .json(&serde_json::json!({"tenant":"present"}))
            .send()
            .json::<[Option<String>; 3]>()
            .unwrap(),
        [
            Some("present".into()),
            Some("present".into()),
            Some("present".into())
        ]
    );
    assert_eq!(
        client
            .post("/optional-body-provider")
            .header("content-type", "application/json")
            .body_str("{")
            .send()
            .status_code(),
        422
    );
    assert_eq!(
        client
            .post("/optional-body-provider")
            .json(&serde_json::json!({"tenant": 42}))
            .send()
            .status_code(),
        422
    );
}

#[depends(provider = FormTenant)]
fn form_tenant(body: Form<BodyAccount>) -> Result<String, fastapi_core::FormExtractError> {
    Ok(body.0.tenant)
}

#[post("/form-provider")]
async fn form_provider(
    first: Depends<FormTenant>,
    body: Form<BodyCommand>,
    fresh: Depends<FormTenant, NoCache>,
) -> Json<(String, u32, String)> {
    Json((first.into_inner().0, body.0.value, fresh.into_inner().0))
}

#[post("/form-provider-only")]
async fn form_provider_only(tenant: Depends<FormTenant>) -> Json<String> {
    Json(tenant.into_inner().0)
}

#[test]
fn form_dependencies_reuse_decoded_inputs_and_document_dependency_only_bodies() {
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(form_provider_route())
        .route_entry(form_provider_only_route())
        .build();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    let body = &spec["paths"]["/form-provider-only"]["post"]["requestBody"];
    assert_eq!(body["required"], true);
    assert!(spec["paths"]["/form-provider-only"]["post"]["responses"]["422"].is_object());
    assert_eq!(
        input_schema(
            &spec,
            &body["content"]["application/x-www-form-urlencoded"]["schema"]
        )["properties"]["tenant"]["type"],
        "string"
    );
    let contracts = spec["paths"]["/form-provider"]["post"]["requestBody"]
        ["content"]["application/x-www-form-urlencoded"]["schema"]["allOf"].as_array().unwrap();
    assert_eq!(contracts.len(), 2);
    let client = TestClient::new(app);
    let response = client
        .post("/form-provider")
        .header("content-type", "application/x-www-form-urlencoded")
        .body_str("tenant=first&tenant=space+and%2Bplus&value=23")
        .send();
    assert_eq!(response.status_code(), 200);
    assert_eq!(
        response.json::<(String, u32, String)>().unwrap(),
        ("space and+plus".into(), 23, "space and+plus".into())
    );
    assert_eq!(
        client
            .post("/form-provider-only")
            .header("content-type", "application/x-www-form-urlencoded")
            .body_str("tenant=single")
            .send()
            .json::<String>()
            .unwrap(),
        "single"
    );
}

#[post("/named-body-provider")]
async fn named_body_provider(
    tenant: Depends<BodyTenant>,
    #[body] value: u32,
    #[body] note: String,
) -> Json<(String, u32, String)> {
    Json((tenant.into_inner().0, value, note))
}

#[test]
fn whole_body_dependency_and_named_handler_fields_keep_one_wire_document() {
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(named_body_provider_route())
        .build();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    let contracts =
        spec["paths"]["/named-body-provider"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"]["allOf"]
            .as_array()
            .unwrap();
    assert_eq!(contracts.len(), 2);
    assert!(
        contracts
            .iter()
            .any(|schema| schema["properties"]["value"]["type"] == "integer"
                && schema["properties"]["note"]["type"] == "string")
    );
    let client = TestClient::new(app);
    let response = client
        .post("/named-body-provider")
        .json(&serde_json::json!({"tenant":"owner", "value":6, "note":"shared"}))
        .send();
    assert_eq!(response.status_code(), 200);
    assert_eq!(
        response.json::<(String, u32, String)>().unwrap(),
        ("owner".into(), 6, "shared".into())
    );
    let invalid = client
        .post("/named-body-provider")
        .json(&serde_json::json!({"tenant":"owner", "value":"wrong"}))
        .send();
    assert_eq!(invalid.status_code(), 422);
    let detail: serde_json::Value = invalid.json().unwrap();
    let locations: Vec<_> = detail["detail"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["loc"].clone())
        .collect();
    assert_eq!(
        locations,
        [
            serde_json::json!(["body", "value"]),
            serde_json::json!(["body", "note"])
        ]
    );
}

struct InvalidTenantInput;

impl From<fastapi_core::JsonExtractError> for InvalidTenantInput {
    fn from(_: fastapi_core::JsonExtractError) -> Self {
        Self
    }
}

impl IntoResponse for InvalidTenantInput {
    fn into_response(self) -> Response {
        Response::with_status(StatusCode::BAD_REQUEST).body_text("invalid tenant input")
    }
}

#[depends(provider = RemappedBodyTenant)]
fn remapped_body_tenant(tenant: Depends<BodyTenant>) -> Result<String, InvalidTenantInput> {
    Ok(tenant.into_inner().0)
}

#[post("/remapped-body-only")]
async fn remapped_body_only(tenant: Depends<RemappedBodyTenant>) -> Json<String> {
    Json(tenant.into_inner().0)
}

#[post("/remapped-body-first")]
async fn remapped_body_first(
    mapped: Depends<RemappedBodyTenant>,
    original: Depends<BodyTenant>,
) -> Json<[String; 2]> {
    Json([mapped.into_inner().0, original.into_inner().0])
}

#[post("/remapped-body-last")]
async fn remapped_body_last(
    original: Depends<BodyTenant>,
    mapped: Depends<RemappedBodyTenant>,
) -> Json<[String; 2]> {
    Json([mapped.into_inner().0, original.into_inner().0])
}

#[test]
fn body_provider_error_conversion_preserves_contracts_without_inventing_validation_responses() {
    for custom_original_error in [false, true] {
        let mut builder = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(remapped_body_only_route())
            .route_entry(remapped_body_first_route())
            .route_entry(remapped_body_last_route());
        if custom_original_error {
            builder = builder.exception_handler(|_, _: fastapi_core::JsonExtractError| {
                Response::with_status(StatusCode::CONFLICT)
            });
        }
        let app = builder.build();
        let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        assert!(
            spec["paths"]["/remapped-body-only"]["post"]["responses"]
                .get("422")
                .is_none()
        );
        for path in ["/remapped-body-first", "/remapped-body-last"] {
            let operation = &spec["paths"][path]["post"];
            assert_eq!(
                operation["responses"].get("422").is_some(),
                !custom_original_error
            );
            let schema = &operation["requestBody"]["content"]["application/json"]["schema"];
            assert_eq!(
                input_schema(&spec, schema)["properties"]["tenant"]["type"],
                "string"
            );
            assert!(
                schema.get("allOf").is_none(),
                "one model keeps one body contract"
            );
        }
        let client = TestClient::new(app);
        let invalid = client
            .post("/remapped-body-only")
            .json(&serde_json::json!({}))
            .send();
        assert_eq!(invalid.status_code(), 400);
        assert_eq!(invalid.text(), "invalid tenant input");
        for path in ["/remapped-body-first", "/remapped-body-last"] {
            let response = client
                .post(path)
                .json(&serde_json::json!({"tenant":"shared"}))
                .send();
            assert_eq!(response.status_code(), 200);
            assert_eq!(
                response.json::<[String; 2]>().unwrap(),
                ["shared", "shared"]
            );
        }
        assert_eq!(
            client
                .post("/remapped-body-first")
                .json(&serde_json::json!({}))
                .send()
                .status_code(),
            400
        );
        // Exact custom handlers are terminal. Without one, the original
        // validation error is collected before the remapped terminal response.
        assert_eq!(
            client
                .post("/remapped-body-last")
                .json(&serde_json::json!({}))
                .send()
                .status_code(),
            if custom_original_error { 409 } else { 400 }
        );
    }
}

#[depends(provider = GenericBody)]
fn generic_body<T>(input: T) -> Result<T, fastapi_core::JsonExtractError>
where
    T: FromRequest + Clone + Send + Sync + 'static,
    fastapi_core::JsonExtractError: From<T::Error>,
{
    Ok(input)
}

#[post("/generic-body-provider")]
async fn generic_body_provider(
    provider: Depends<GenericBody<Json<u32>>>,
    body: Json<u32>,
) -> Json<[u32; 2]> {
    Json([provider.into_inner().0.0, body.0])
}

#[test]
fn generic_provider_keeps_function_bounds_and_shares_the_body() {
    let app = App::builder()
        .openapi(OpenApiConfig::new())
        .route_entry(generic_body_provider_route())
        .build();
    let client = TestClient::new(app);
    let response = client.post("/generic-body-provider").json(&17_u32).send();
    assert_eq!(response.status_code(), 200);
    assert_eq!(response.json::<[u32; 2]>().unwrap(), [17, 17]);
    assert_eq!(
        client
            .post("/generic-body-provider")
            .json(&"invalid")
            .send()
            .status_code(),
        422
    );
}

mod provider_output_contracts {
    use super::*;
    use fastapi_core::extract::QueryExtractError;
    use serde_json::{Value, json};
    use std::result::Result as RustResult;

    type QueryReply<T> = RustResult<T, QueryExtractError>;
    static ALIAS_CALLS: AtomicUsize = AtomicUsize::new(0);

    #[derive(Clone)]
    struct AliasValue(u32);
    type AliasReply = QueryReply<AliasValue>;

    #[depends(provider = AliasedValue)]
    fn aliased_value(#[query(alias = "limit")] value: u32) -> AliasReply {
        ALIAS_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(AliasValue(value))
    }

    #[depends(provider = RenamedResult)]
    async fn renamed_result(value: Depends<AliasedValue>) -> RustResult<u32, QueryExtractError> {
        Ok(value.into_inner().0.0 + 1)
    }

    #[get("/provider-result-alias")]
    async fn aliased_route(
        first: Depends<RenamedResult>,
        repeated: Depends<AliasedValue>,
        fresh: Depends<AliasedValue, NoCache>,
    ) -> Json<[u32; 3]> {
        Json([
            first.into_inner().0,
            repeated.into_inner().0.0,
            fresh.into_inner().0.0,
        ])
    }

    #[test]
    fn result_aliases_preserve_nested_caches_exact_errors_and_openapi() {
        assert_eq!(aliased_value(4).unwrap().0, 4);
        ALIAS_CALLS.store(0, Ordering::SeqCst);
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(aliased_route_route())
            .build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let operation = &spec["paths"]["/provider-result-alias"]["get"];
        assert_eq!(operation["parameters"].as_array().unwrap().len(), 1);
        assert_eq!(operation["parameters"][0]["name"], "limit");
        assert_eq!(operation["parameters"][0]["required"], true);
        assert_eq!(operation["parameters"][0]["schema"]["type"], "integer");
        assert!(operation["responses"].get("422").is_some());
        let client = TestClient::new(app);
        assert_eq!(
            client
                .get("/provider-result-alias?limit=7")
                .send()
                .json::<[u32; 3]>()
                .unwrap(),
            [8, 7, 7]
        );
        assert_eq!(ALIAS_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(
            client
                .get("/provider-result-alias?limit=invalid")
                .send()
                .status_code(),
            422
        );
        assert_eq!(ALIAS_CALLS.load(Ordering::SeqCst), 2);

        let custom = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(aliased_route_route())
            .exception_handler(|_, _: QueryExtractError| {
                Response::with_status(StatusCode::CONFLICT)
            })
            .build();
        let spec: Value = serde_json::from_str(custom.openapi_spec().unwrap()).unwrap();
        assert!(
            spec["paths"]["/provider-result-alias"]["get"]["responses"]
                .get("422")
                .is_none()
        );
        assert_eq!(
            TestClient::new(custom)
                .get("/provider-result-alias")
                .send()
                .status_code(),
            409
        );
    }

    trait Configuration {
        const BASE: u32;
    }

    struct NonClone;

    impl Configuration for NonClone {
        const BASE: u32 = 19;
    }

    impl Configuration for std::rc::Rc<()> {
        const BASE: u32 = 7;
    }

    impl Configuration for std::cell::Cell<()> {
        const BASE: u32 = 11;
    }

    static CONFIG_CALLS: AtomicUsize = AtomicUsize::new(0);
    type ConfigReply = RustResult<u32, Infallible>;

    #[depends(provider = Configured)]
    fn configured<T: Configuration, const N: u32>() -> ConfigReply {
        CONFIG_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(T::BASE + N)
    }

    #[get("/provider-generics")]
    async fn configured_route(
        first: Depends<Configured<std::rc::Rc<()>, 1>>,
        repeated: Depends<Configured<std::rc::Rc<()>, 1>>,
        different_const: Depends<Configured<std::rc::Rc<()>, 2>>,
        different_type: Depends<Configured<std::cell::Cell<()>, 1>>,
        fresh: Depends<Configured<std::rc::Rc<()>, 1>, NoCache>,
    ) -> Json<[u32; 5]> {
        Json([
            first.into_inner().0,
            repeated.into_inner().0,
            different_const.into_inner().0,
            different_type.into_inner().0,
            fresh.into_inner().0,
        ])
    }

    #[test]
    fn generic_configuration_has_independent_identity_without_value_or_auto_trait_bounds() {
        fn assert_provider<T: Clone + Send + Sync>() {}
        assert_provider::<Configured<std::rc::Rc<()>, 1>>();
        assert_provider::<Configured<NonClone, 1>>();
        assert_eq!(configured::<std::rc::Rc<()>, 3>().unwrap(), 10);
        assert_eq!(
            std::mem::size_of::<Configured<std::rc::Rc<()>, 1>>(),
            std::mem::size_of::<u32>()
        );
        CONFIG_CALLS.store(0, Ordering::SeqCst);
        let app = || App::builder().route_entry(configured_route_route()).build();
        assert_eq!(
            TestClient::new(app())
                .get("/provider-generics")
                .send()
                .json::<[u32; 5]>()
                .unwrap(),
            [8, 8, 9, 12, 8]
        );
        assert_eq!(CONFIG_CALLS.load(Ordering::SeqCst), 4);
        CONFIG_CALLS.store(0, Ordering::SeqCst);
        let overridden = app();
        overridden.override_dependency_value(Configured::<std::rc::Rc<()>, 1>::from_value(99));
        assert_eq!(
            TestClient::new(overridden)
                .get("/provider-generics")
                .send()
                .json::<[u32; 5]>()
                .unwrap(),
            [99, 99, 9, 12, 99]
        );
        assert_eq!(CONFIG_CALLS.load(Ordering::SeqCst), 2);
    }

    #[derive(Clone)]
    struct PlainValue(u32);

    #[depends(infallible)]
    fn plain_value(_request: &Request) -> PlainValue {
        PlainValue(40)
    }

    static UNIT_CALLS: AtomicUsize = AtomicUsize::new(0);

    #[depends(provider = UnitGuard, infallible)]
    fn unit_guard() {
        UNIT_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    #[depends(provider = ResultAsValue, infallible)]
    fn result_as_value() -> RustResult<u32, ()> {
        Err(())
    }

    #[get("/infallible-provider")]
    async fn infallible_route(
        value: Depends<PlainValue>,
        _guard: Depends<UnitGuard>,
        _cached_guard: Depends<UnitGuard>,
        result: Depends<ResultAsValue>,
    ) -> Json<(u32, bool)> {
        Json((value.into_inner().0, result.into_inner().0.is_err()))
    }

    #[test]
    fn infallible_plain_unit_and_result_values_keep_their_declared_semantics() {
        UNIT_CALLS.store(0, Ordering::SeqCst);
        assert_eq!(plain_value(&Request::new(Method::Get, "/direct")).0, 40);
        assert!(result_as_value().is_err());
        let client = TestClient::new(App::builder().route_entry(infallible_route_route()).build());
        assert_eq!(
            client
                .get("/infallible-provider")
                .send()
                .json::<(u32, bool)>()
                .unwrap(),
            (40, true)
        );
        assert_eq!(UNIT_CALLS.load(Ordering::SeqCst), 1);
    }

    #[depends(provider = PlainPage, infallible, error = QueryExtractError)]
    fn plain_page(#[query] page: u32) -> u32 {
        page + 1
    }

    #[get("/infallible-input")]
    async fn infallible_input(value: Depends<PlainPage>) -> Json<u32> {
        Json(value.into_inner().0)
    }

    #[test]
    fn infallible_functions_retain_typed_fallible_input_contracts() {
        assert_eq!(plain_page(3), 4);
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(infallible_input_route())
            .build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let operation = &spec["paths"]["/infallible-input"]["get"];
        assert_eq!(operation["parameters"][0]["name"], "page");
        assert!(operation["responses"].get("422").is_some());
        let client = TestClient::new(app);
        assert_eq!(
            client
                .get("/infallible-input?page=5")
                .send()
                .json::<u32>()
                .unwrap(),
            6
        );
        let invalid = client.get("/infallible-input?page=bad").send();
        assert_eq!(invalid.status_code(), 422);
        assert_eq!(
            invalid.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["query", "page"])
        );
        let custom = App::builder()
            .route_entry(infallible_input_route())
            .exception_handler(|_, _: QueryExtractError| {
                Response::with_status(StatusCode::CONFLICT)
            })
            .build();
        assert_eq!(
            TestClient::new(custom)
                .get("/infallible-input")
                .send()
                .status_code(),
            409
        );
    }

    type LeasePair<T> = (T, Option<CleanupFn>);
    type LeaseReply<T> = RustResult<LeasePair<T>, fastapi_core::extract::StateExtractError>;

    #[depends(provider = AliasLease, cleanup)]
    fn alias_lease(State(events): State<Events>) -> LeaseReply<u32> {
        events.lock().unwrap().push("alias acquired");
        let release: CleanupFn = Box::new(move || {
            Box::pin(async move {
                events.lock().unwrap().push("alias released");
            })
        });
        Ok((5, Some(release)))
    }

    #[depends(provider = PlainLease, cleanup, infallible, error = fastapi_core::extract::StateExtractError)]
    async fn plain_lease(
        _alias: DependsCleanup<AliasLease>,
        State(events): State<Events>,
    ) -> LeasePair<u32> {
        events.lock().unwrap().push("plain acquired");
        let release: CleanupFn = Box::new(move || {
            Box::pin(async move {
                events.lock().unwrap().push("plain released");
            })
        });
        (7, Some(release))
    }

    #[get("/provider-output-cleanup")]
    async fn cleanup_route(
        local: DependsCleanup<PlainLease, FunctionScope>,
        request: DependsCleanup<AliasLease>,
        tasks: BackgroundTasks,
        State(events): State<Events>,
    ) -> Json<[u32; 2]> {
        events.lock().unwrap().push("handler");
        tasks.add(move || events.lock().unwrap().push("background"));
        Json([local.into_inner().0, request.into_inner().0])
    }

    #[test]
    fn aliased_and_infallible_cleanup_outputs_share_real_resource_lifetimes() {
        let events = Events::default();
        let client = TestClient::new(
            App::builder()
                .state(Arc::clone(&events))
                .route_entry(cleanup_route_route())
                .build(),
        );
        assert_eq!(
            client
                .get("/provider-output-cleanup")
                .send()
                .json::<[u32; 2]>()
                .unwrap(),
            [7, 5]
        );
        assert_eq!(
            *events.lock().unwrap(),
            [
                "alias acquired",
                "plain acquired",
                "handler",
                "plain released",
                "background",
                "alias released"
            ]
        );
    }
}

mod upload_providers {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Write as _;

    #[depends(provider = Scan)]
    fn scan(
        #[form(alias = "batch-id")] batch: u16,
        #[file(alias = "image-data")] data: Vec<u8>,
        pages: Option<Vec<UploadFile>>,
    ) -> Result<Value, MultipartInputError> {
        let names = pages.as_ref().map(|files| {
            files
                .iter()
                .map(|file| file.filename.as_str())
                .collect::<Vec<_>>()
        });
        Ok(json!([batch, data, names]))
    }

    #[post("/scan")]
    async fn scan_only(scan: Depends<Scan>) -> Json<Value> {
        Json(scan.into_inner().0)
    }

    #[post("/shared-scan")]
    async fn shared_scan(
        first: Depends<Scan>,
        #[file(alias = "image-data")] original: UploadFile,
        fresh: Depends<Scan, NoCache>,
    ) -> Json<Value> {
        Json(json!([
            first.into_inner().0,
            original.into_bytes().unwrap(),
            fresh.into_inner().0
        ]))
    }

    #[derive(Deserialize, JsonSchema, Validate)]
    #[serde(deny_unknown_fields)]
    struct Caption {
        #[serde(rename = "display-name")]
        #[validate(length(min = 2))]
        name: String,
    }

    #[depends(provider = Captioned)]
    async fn captioned(
        document: UploadFile,
        caption: Valid<Form<Caption>>,
    ) -> Result<Value, MultipartInputError> {
        Ok(json!([caption.name, document.filename, document.size()]))
    }

    #[post("/caption")]
    async fn with_caption(value: Depends<Captioned>) -> Json<Value> {
        Json(value.into_inner().0)
    }

    #[depends(provider = Thumbnail)]
    fn thumbnail(#[file] preview: Option<Vec<u8>>) -> Result<Option<Vec<u8>>, MultipartInputError> {
        Ok(preview)
    }

    #[post("/thumbnail")]
    async fn thumbnail_only(value: Depends<Thumbnail>) -> Json<Option<Vec<u8>>> {
        Json(value.into_inner().0)
    }

    fn client() -> TestClient<App> {
        TestClient::new(
            App::builder()
                .state(MultipartConfig::new().spool_threshold(1))
                .openapi(OpenApiConfig::new())
                .route_entry(scan_only_route())
                .route_entry(shared_scan_route())
                .route_entry(with_caption_route())
                .route_entry(thumbnail_only_route())
                .build(),
        )
    }

    type Part<'a> = (&'a str, Option<&'a str>, &'a [u8]);

    fn send(
        client: &TestClient<App>,
        path: &str,
        parts: &[Part<'_>],
    ) -> fastapi_rust::TestResponse {
        let mut body = Vec::new();
        for &(name, filename, data) in parts {
            write!(
                body,
                "--b\r\nContent-Disposition: form-data; name=\"{name}\""
            )
            .unwrap();
            if let Some(filename) = filename {
                write!(body, "; filename=\"{filename}\"").unwrap();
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

    #[test]
    fn file_arguments_share_spooled_input_with_the_handler_and_uncached_providers() {
        let client = client();
        let parts: &[Part<'_>] = &[
            ("batch-id", None, b"7"),
            ("image-data", Some("scan"), &[0, 255, 1]),
            ("pages", Some("second"), b"two"),
            ("pages", Some("first"), b"one"),
        ];
        let expected = json!([7, [0, 255, 1], ["second", "first"]]);
        let shared = send(&client, "/shared-scan", parts);
        assert_eq!(shared.status_code(), 200);
        assert_eq!(
            shared.json::<Value>().unwrap(),
            json!([expected, [0, 255, 1], expected])
        );
        assert_eq!(
            send(&client, "/scan", &parts[..2]).json::<Value>().unwrap(),
            json!([7, [0, 255, 1], null])
        );
        let missing = send(&client, "/scan", &parts[..1]);
        assert_eq!(missing.status_code(), 422);
        assert_eq!(
            missing.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["body", "image-data"])
        );
        let mut invalid = parts[..3].to_vec();
        invalid.push(("pages", None, b"text"));
        let error = send(&client, "/scan", &invalid);
        assert_eq!(error.status_code(), 422);
        assert_eq!(
            error.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["body", "pages", 1])
        );
    }

    #[test]
    fn optional_files_distinguish_absent_empty_and_malformed_input() {
        let client = client();
        assert_eq!(
            client.post("/thumbnail").send().json::<Value>().unwrap(),
            Value::Null
        );
        let empty = send(&client, "/thumbnail", &[("preview", Some("blank"), b"")]);
        assert_eq!(empty.json::<Value>().unwrap(), json!([]));
        let wrong_kind = send(&client, "/thumbnail", &[("preview", None, b"text")]);
        assert_eq!(wrong_kind.status_code(), 422);
        assert_eq!(
            wrong_kind.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["body", "preview"])
        );
        let malformed = client
            .post("/thumbnail")
            .header_str("content-type", "multipart/form-data; boundary=b")
            .body_str("--broken")
            .send();
        assert_eq!(malformed.status_code(), 400);
    }

    #[test]
    fn validated_provider_form_reads_only_text_and_preserves_wire_error_locations() {
        let client = client();
        let upload = |name: &[u8]| {
            send(
                &client,
                "/caption",
                &[
                    ("document", Some("cover"), &[255, 0]),
                    ("display-name", None, name),
                ],
            )
        };
        assert_eq!(
            upload(b"A+B").json::<Value>().unwrap(),
            json!(["A+B", "cover", 2])
        );
        let invalid = upload(b"x");
        assert_eq!(invalid.status_code(), 422);
        assert_eq!(
            invalid.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["body", "display-name"])
        );
    }

    #[test]
    fn provider_only_uploads_publish_multipart_contracts_with_file_cardinality() {
        let spec: Value = client().get("/openapi.json").send().json().unwrap();
        for path in ["/scan", "/caption", "/thumbnail"] {
            let operation = &spec["paths"][path]["post"];
            let body = &operation["requestBody"];
            assert_eq!(body["required"], path != "/thumbnail");
            assert_eq!(body["content"].as_object().unwrap().len(), 1);
            assert!(operation["responses"]["422"].is_object());
            let schema = &body["content"]["multipart/form-data"]["schema"];
            match path {
                "/scan" => {
                    let constraints = schema["allOf"].as_array().unwrap();
                    assert_eq!(constraints.len(), 2);
                    let files = constraints
                        .iter()
                        .find(|part| part["properties"]["pages"].is_object())
                        .unwrap();
                    assert_eq!(files["required"], json!(["image-data"]));
                    assert_eq!(files["properties"]["image-data"]["format"], "binary");
                    assert_eq!(files["properties"]["pages"]["items"]["format"], "binary");
                    assert!(constraints.iter().any(|part| {
                        part["properties"]["batch-id"]["type"] == "integer"
                            && part["required"] == json!(["batch-id"])
                    }));
                }
                "/caption" => {
                    assert_eq!(schema["properties"]["display-name"]["type"], "string");
                    assert_eq!(schema["properties"]["document"]["format"], "binary");
                    let required = schema["required"].as_array().unwrap();
                    assert!(required.contains(&json!("display-name")));
                    assert!(required.contains(&json!("document")));
                }
                _ => assert_eq!(schema["properties"]["preview"]["format"], "binary"),
            }
        }
    }
}

mod path_providers {
    use super::*;
    use fastapi_rust::{AppBuildError, PathExtractError};
    use serde_json::{Value, json};

    #[depends(provider = ItemId)]
    fn item_id(#[path(alias = "item_id")] id: u64) -> Result<u64, PathExtractError> {
        Ok(id)
    }

    #[depends(provider = NestedItemId)]
    fn nested_item_id(item: Depends<ItemId>) -> Result<u64, PathExtractError> {
        Ok(item.into_inner().0)
    }

    #[get("/provided/{item_id}")]
    async fn provided(
        item: Depends<NestedItemId>,
        fresh: Depends<ItemId, NoCache>,
    ) -> Json<[u64; 2]> {
        Json([item.into_inner().0, fresh.into_inner().0])
    }

    #[get("/named/{item_id}")]
    async fn named(
        #[path(alias = "item_id")] selected: u64,
        #[query(alias = "item_id")] alternate: Option<u64>,
    ) -> Json<(u64, Option<u64>)> {
        Json((selected, alternate))
    }

    type AliasedId = Path<u64>;

    #[get("/aliased/{item_id}")]
    async fn aliased(item: AliasedId) -> Json<u64> {
        Json(item.into_inner())
    }

    #[test]
    fn named_and_aliased_path_inputs_work_through_nested_dependencies() {
        assert_eq!(item_id(42).unwrap(), 42, "direct calls retain plain values");
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(provided_route())
            .route_entry(named_route())
            .route_entry(aliased_route())
            .build();
        let client = TestClient::new(app);
        assert_eq!(
            client
                .get("/provided/41")
                .send()
                .json::<[u64; 2]>()
                .unwrap(),
            [41, 41]
        );
        assert_eq!(
            client
                .get("/named/41?item_id=99")
                .send()
                .json::<(u64, Option<u64>)>()
                .unwrap(),
            (41, Some(99))
        );
        assert_eq!(client.get("/aliased/41").send().json::<u64>().unwrap(), 41);
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        for path in [
            "/provided/{item_id}",
            "/named/{item_id}",
            "/aliased/{item_id}",
        ] {
            let operation = &spec["paths"][path]["get"];
            let parameters = operation["parameters"].as_array().unwrap();
            let path_parameters: Vec<_> = parameters
                .iter()
                .filter(|parameter| parameter["in"] == "path")
                .collect();
            assert_eq!(path_parameters.len(), 1);
            assert_eq!(path_parameters[0]["name"], "item_id");
            assert_eq!(path_parameters[0]["required"], true);
            assert_eq!(path_parameters[0]["schema"]["type"], "integer");
            assert!(operation["responses"]["422"].is_object());
        }
        for path in ["/provided/invalid", "/named/invalid", "/aliased/invalid"] {
            let invalid = client.get(path).send();
            assert_eq!(invalid.status_code(), 422, "{path}");
            assert_eq!(
                invalid.json::<Value>().unwrap()["detail"][0]["loc"],
                json!(["path", "item_id"])
            );
        }
    }

    #[derive(Deserialize, JsonSchema)]
    struct Identifiers {
        #[serde(rename = "org_id")]
        organization: u32,
        item_id: u64,
    }

    type IdentifierPath = Path<Identifiers>;

    #[depends(provider = GroupedIds)]
    fn grouped_ids(path: IdentifierPath) -> Result<(u32, u64), PathExtractError> {
        Ok((path.organization, path.item_id))
    }

    #[depends(provider = TupleIds)]
    fn tuple_ids(Path(ids): Path<(u32, u64)>) -> Result<(u32, u64), PathExtractError> {
        Ok(ids)
    }

    #[get("/model/{item_id}")]
    async fn model(item: Depends<GroupedIds>) -> Json<(u32, u64)> {
        Json(item.into_inner().0)
    }

    #[get("/tuple/{item_id}")]
    async fn tuple(item: Depends<TupleIds>) -> Json<(u32, u64)> {
        Json(item.into_inner().0)
    }

    #[get("/direct-tuple/{item_id}")]
    async fn direct_tuple(Path(ids): Path<(u32, u64)>) -> Json<(u32, u64)> {
        Json(ids)
    }

    #[get("/named-provider/{item_id}")]
    async fn named_provider(#[path] org_id: u32, item: Depends<ItemId>) -> Json<(u32, u64)> {
        Json((org_id, item.into_inner().0))
    }

    #[get("/prefix-only")]
    async fn prefix_only(Path(org): Path<u32>) -> Json<u32> {
        Json(org)
    }

    #[test]
    fn grouped_and_named_dependency_paths_use_final_router_prefixes() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .include_router(
                APIRouter::new()
                    .prefix("/orgs/{org_id}")
                    .route_entry(model_route())
                    .route_entry(tuple_route())
                    .route_entry(direct_tuple_route())
                    .route_entry(named_provider_route())
                    .route_entry(prefix_only_route()),
            )
            .build();
        let client = TestClient::new(app);
        let spec: Value = client.get("/openapi.json").send().json().unwrap();
        for suffix in ["model", "tuple", "direct-tuple", "named-provider"] {
            let response = client.get(&format!("/orgs/7/{suffix}/9001")).send();
            assert_eq!(response.status_code(), 200, "{suffix}");
            assert_eq!(response.json::<(u32, u64)>().unwrap(), (7, 9001));
            let path = format!("/orgs/{{org_id}}/{suffix}/{{item_id}}");
            let parameters = spec["paths"][path]["get"]["parameters"].as_array().unwrap();
            assert_eq!(parameters.len(), 2);
            assert_eq!(parameters[0]["name"], "org_id");
            assert_eq!(parameters[1]["name"], "item_id");
            assert!(parameters.iter().all(|parameter| {
                parameter["in"] == "path"
                    && parameter["required"] == true
                    && parameter["schema"]["type"] == "integer"
            }));
        }
        assert_eq!(
            client
                .get("/orgs/7/prefix-only")
                .send()
                .json::<u32>()
                .unwrap(),
            7
        );
        assert_eq!(
            spec["paths"]["/orgs/{org_id}/prefix-only"]["get"]["parameters"][0]["schema"]["type"],
            "integer"
        );
        let invalid = client.get("/orgs/7/named-provider/invalid").send();
        assert_eq!(invalid.status_code(), 422);
        assert_eq!(
            invalid.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["path", "item_id"])
        );
    }

    #[get("/guarded/{item_id}")]
    async fn guarded() -> &'static str {
        "allowed"
    }

    #[test]
    fn inherited_dependencies_can_own_every_path_argument() {
        for global in [false, true] {
            let dependency = RouterDependency::from_extractor::<Depends<ItemId>>();
            let builder = App::builder().openapi(OpenApiConfig::new());
            let app = if global {
                builder
                    .dependency(dependency)
                    .route_entry(guarded_route())
                    .build()
            } else {
                builder
                    .include_router(
                        APIRouter::new()
                            .dependency(dependency)
                            .route_entry(guarded_route()),
                    )
                    .build()
            };
            let client = TestClient::new(app);
            assert_eq!(client.get("/guarded/31").send().status_code(), 200);
            assert_eq!(
                client.get("/guarded/not-a-number").send().status_code(),
                422
            );
            let spec: Value = client.get("/openapi.json").send().json().unwrap();
            let parameters = spec["paths"]["/guarded/{item_id}"]["get"]["parameters"]
                .as_array()
                .unwrap();
            assert_eq!(parameters.len(), 1);
            assert_eq!(parameters[0]["name"], "item_id");
            assert_eq!(parameters[0]["schema"]["type"], "integer");
        }
    }

    #[derive(Deserialize)]
    struct DecodedId(u64);

    type UndocumentedPath = Path<DecodedId>;

    #[depends(provider = Decoded)]
    fn decoded(path: UndocumentedPath) -> Result<u64, PathExtractError> {
        Ok(path.into_inner().0)
    }

    #[get("/decoded/{id}")]
    async fn decoded_route(item: Depends<Decoded>) -> Json<u64> {
        Json(item.into_inner().0)
    }

    #[test]
    fn path_binding_does_not_require_a_schema_for_deserialize_only_providers() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(decoded_route_route())
            .build();
        let client = TestClient::new(app);
        assert_eq!(client.get("/decoded/17").send().json::<u64>().unwrap(), 17);
        assert_eq!(client.get("/decoded/invalid").send().status_code(), 422);
    }

    #[derive(Deserialize, JsonSchema)]
    struct SerdeAlias {
        #[serde(alias = "item_id")]
        id: u64,
    }

    #[get("/serde-alias/{item_id}")]
    async fn serde_alias(Path(item): Path<SerdeAlias>) -> Json<u64> {
        Json(item.id)
    }

    #[derive(Deserialize, JsonSchema)]
    struct DefaultedTuple(u64, #[serde(default)] String);

    #[get("/defaulted-tuple/{id}")]
    async fn defaulted_tuple(Path(item): Path<DefaultedTuple>) -> Json<(u64, String)> {
        Json((item.0, item.1))
    }

    #[test]
    fn build_validation_preserves_serde_aliases_and_defaulted_tuple_elements() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(serde_alias_route())
            .route_entry(defaulted_tuple_route())
            .build();
        let client = TestClient::new(app);
        assert_eq!(
            client.get("/serde-alias/29").send().json::<u64>().unwrap(),
            29
        );
        assert_eq!(
            client
                .get("/defaulted-tuple/31")
                .send()
                .json::<(u64, String)>()
                .unwrap(),
            (31, String::new())
        );
    }

    #[get("/unbound/{id}")]
    async fn unbound() -> &'static str {
        "cannot be registered without a dependency"
    }

    #[get("/missing")]
    async fn missing(_item: Depends<ItemId>) -> &'static str {
        "cannot supply item_id"
    }

    #[get("/missing-group")]
    async fn missing_group(_path: Path<u64>) -> &'static str {
        "cannot supply any path parameters"
    }

    #[get("/wrong-arity/{id}")]
    async fn wrong_arity(_path: Path<(u32, u64)>) -> &'static str {
        "requires a router prefix with one capture"
    }

    #[test]
    fn invalid_dependency_paths_fail_before_an_application_is_published() {
        let missing_binding = App::builder().route_entry(unbound_route()).try_build();
        assert!(matches!(
            missing_binding,
            Err(AppBuildError::UnboundPathParameter { name, .. }) if name == "id"
        ));
        let missing_capture = App::builder().route_entry(missing_route()).try_build();
        assert!(matches!(
            missing_capture,
            Err(AppBuildError::MissingPathParameter { name, .. }) if name == "item_id"
        ));
        let missing_group = App::builder()
            .route_entry(missing_group_route())
            .try_build();
        assert!(matches!(
            missing_group,
            Err(AppBuildError::MissingPathParameters { .. })
        ));
        let wrong_arity = App::builder().route_entry(wrong_arity_route()).try_build();
        assert!(matches!(
            wrong_arity,
            Err(AppBuildError::PathTupleArity { .. })
        ));
    }
}

mod query_defaults {
    use super::*;
    use fastapi_rust::QueryExtractError;
    use serde_json::{Value, json};

    type PageLimit = u16;
    type Ratio = f32;
    type DefaultValues = (PageLimit, String, bool, i64, Ratio, [u16; 2]);

    #[get("/query-defaults")]
    async fn literal_defaults(
        #[query(alias = "page-size", default = 20)] size: PageLimit,
        #[query(default = "guest".to_owned())] owner: String,
        #[query(default = true)] active: bool,
        #[query(default = -3)] offset: i64,
        #[query(default = 0.1)] ratio: Ratio,
        #[query(default = [2, 4])] pair: [u16; 2],
    ) -> Json<DefaultValues> {
        Json((size, owner, active, offset, ratio, pair))
    }

    #[get("/query-defaults/direct")]
    async fn directly_called() -> Json<DefaultValues> {
        literal_defaults(0, String::new(), false, 0, 0.0, [0, 0]).await
    }

    fn parameter<'a>(spec: &'a Value, path: &str, name: &str) -> &'a Value {
        spec["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|parameter| parameter["name"] == name && parameter["in"] == "query")
            .unwrap()
    }

    #[test]
    fn literal_query_defaults_preserve_aliases_presence_and_declared_numeric_types() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(literal_defaults_route())
            .route_entry(directly_called_route())
            .build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        for (name, default) in [
            ("page-size", json!(20)),
            ("active", json!(true)),
            ("offset", json!(-3)),
            ("ratio", serde_json::to_value(0.1_f32).unwrap()),
            ("pair", json!([2, 4])),
        ] {
            let parameter = parameter(&spec, "/query-defaults", name);
            assert_eq!(parameter["required"], false, "{name}");
            assert_eq!(parameter["schema"]["default"], default, "{name}");
        }
        let owner = parameter(&spec, "/query-defaults", "owner");
        assert_eq!(owner["required"], false);
        assert!(owner["schema"].get("default").is_none());
        let client = TestClient::new(app);
        let absent = client.get("/query-defaults").send();
        assert_eq!(absent.status_code(), 200);
        assert_eq!(
            absent.json::<DefaultValues>().unwrap(),
            (20, "guest".to_owned(), true, -3, 0.1_f32, [2, 4])
        );
        let supplied = client
            .get("/query-defaults?page-size=7&owner=&active=false&offset=-11&ratio=0.5&pair=7&pair=9")
            .send();
        assert_eq!(supplied.status_code(), 200);
        assert_eq!(
            supplied.json::<DefaultValues>().unwrap(),
            (7, String::new(), false, -11, 0.5, [7, 9])
        );
        for path in [
            "/query-defaults?page-size=invalid",
            "/query-defaults?page-size=",
            "/query-defaults?pair=1",
            "/query-defaults?pair=1&pair=invalid",
        ] {
            let invalid = client.get(path).send();
            assert_eq!(invalid.status_code(), 422, "{path}");
            assert_eq!(
                invalid.json::<Value>().unwrap()["detail"][0]["loc"][0],
                "query"
            );
        }
        assert_eq!(
            client
                .get("/query-defaults/direct")
                .send()
                .json::<DefaultValues>()
                .unwrap(),
            (0, String::new(), false, 0, 0.0, [0, 0]),
            "ordinary Rust calls preserve the declared argument values"
        );
    }

    static ROUTE_DEFAULT_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn next_quota() -> usize {
        100 + ROUTE_DEFAULT_CALLS.fetch_add(1, Ordering::SeqCst)
    }

    #[get("/dynamic-query-default")]
    async fn dynamic_default(
        #[query(alias = "quota", default = next_quota())] amount: usize,
        #[query(alias = "other")] _other: Option<u32>,
    ) -> Json<usize> {
        Json(amount)
    }

    #[test]
    fn dynamic_query_defaults_execute_only_for_valid_requests_with_an_absent_value() {
        ROUTE_DEFAULT_CALLS.store(0, Ordering::SeqCst);
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(dynamic_default_route())
            .build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let quota = parameter(&spec, "/dynamic-query-default", "quota");
        assert_eq!(quota["required"], false);
        assert!(quota["schema"].get("default").is_none());
        assert_eq!(ROUTE_DEFAULT_CALLS.load(Ordering::SeqCst), 0);
        let client = TestClient::new(app);
        assert_eq!(client.get("/openapi.json").send().status_code(), 200);
        assert_eq!(
            client
                .get("/dynamic-query-default?quota=0")
                .send()
                .json::<usize>()
                .unwrap(),
            0
        );
        for query in ["quota=invalid", "quota=", "other=invalid"] {
            let invalid = client
                .get(&format!("/dynamic-query-default?{query}"))
                .send();
            assert_eq!(invalid.status_code(), 422, "{query}");
        }
        assert_eq!(ROUTE_DEFAULT_CALLS.load(Ordering::SeqCst), 0);
        for expected in [100, 101] {
            assert_eq!(
                client
                    .get("/dynamic-query-default")
                    .send()
                    .json::<usize>()
                    .unwrap(),
                expected
            );
        }
        assert_eq!(client.get("/openapi.json").send().status_code(), 200);
        assert_eq!(ROUTE_DEFAULT_CALLS.load(Ordering::SeqCst), 2);
    }

    #[depends(provider = DefaultPage)]
    fn default_page(
        #[query(alias = "page-size", default = 50)] size: PageLimit,
    ) -> Result<PageLimit, QueryExtractError> {
        Ok(size)
    }

    #[depends(provider = NestedDefaultPage)]
    fn nested_page(page: Depends<DefaultPage>) -> Result<PageLimit, QueryExtractError> {
        Ok(page.into_inner().0)
    }

    #[depends(cleanup, provider = DefaultLabel)]
    fn default_label(
        #[query(default = "fallback".to_string())] label: String,
    ) -> Result<(String, Option<CleanupFn>), QueryExtractError> {
        Ok((label, None))
    }

    #[get("/provided-query-defaults")]
    async fn provided_defaults(
        page: Depends<NestedDefaultPage>,
        fresh: Depends<DefaultPage, NoCache>,
        label: DependsCleanup<DefaultLabel>,
    ) -> Json<(PageLimit, PageLimit, String)> {
        Json((
            page.into_inner().0,
            fresh.into_inner().0,
            label.into_inner().0,
        ))
    }

    #[get("/provided-query-defaults/conflicting")]
    async fn conflicting_defaults(
        #[query(alias = "page-size", default = 20)] direct: PageLimit,
        page: Depends<NestedDefaultPage>,
    ) -> Json<[PageLimit; 2]> {
        Json([direct, page.into_inner().0])
    }

    #[get("/provided-query-defaults/required")]
    async fn required_consumer(
        #[query(alias = "page-size")] direct: PageLimit,
        page: Depends<NestedDefaultPage>,
    ) -> Json<[PageLimit; 2]> {
        Json([direct, page.into_inner().0])
    }

    #[test]
    fn provider_defaults_compose_through_nested_fresh_and_cleanup_dependencies() {
        assert_eq!(default_page(0).unwrap(), 0);
        assert_eq!(default_label(String::new()).unwrap().0, "");
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(provided_defaults_route())
            .route_entry(conflicting_defaults_route())
            .route_entry(required_consumer_route())
            .build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let page = parameter(&spec, "/provided-query-defaults", "page-size");
        assert_eq!(page["required"], false);
        assert_eq!(page["schema"]["default"], 50);
        let label = parameter(&spec, "/provided-query-defaults", "label");
        assert_eq!(label["required"], false);
        assert!(label["schema"].get("default").is_none());
        for (path, required) in [
            ("/provided-query-defaults/conflicting", false),
            ("/provided-query-defaults/required", true),
        ] {
            let page = parameter(&spec, path, "page-size");
            assert_eq!(page["required"], required);
            assert!(page["schema"].get("default").is_none(), "{path}");
        }
        let client = TestClient::new(app);
        assert_eq!(
            client
                .get("/provided-query-defaults")
                .send()
                .json::<(PageLimit, PageLimit, String)>()
                .unwrap(),
            (50, 50, "fallback".to_owned())
        );
        assert_eq!(
            client
                .get("/provided-query-defaults?page-size=9&label=custom")
                .send()
                .json::<(PageLimit, PageLimit, String)>()
                .unwrap(),
            (9, 9, "custom".to_owned())
        );
        assert_eq!(
            client
                .get("/provided-query-defaults/conflicting")
                .send()
                .json::<[PageLimit; 2]>()
                .unwrap(),
            [20, 50]
        );
        assert_eq!(
            client
                .get("/provided-query-defaults/required")
                .send()
                .status_code(),
            422
        );
        let invalid = client
            .get("/provided-query-defaults?page-size=invalid")
            .send();
        assert_eq!(invalid.status_code(), 422);
        assert_eq!(
            invalid.json::<Value>().unwrap()["detail"][0]["loc"],
            json!(["query", "page-size"])
        );
    }

    #[derive(Deserialize)]
    struct UndocumentedLimit(u16);

    static PROVIDER_DEFAULT_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn fresh_limit() -> UndocumentedLimit {
        PROVIDER_DEFAULT_CALLS.fetch_add(1, Ordering::SeqCst);
        UndocumentedLimit(31)
    }

    #[depends(provider = DynamicLimit)]
    fn dynamic_limit(
        #[query(alias = "limit", default = fresh_limit())] limit: UndocumentedLimit,
    ) -> Result<u16, QueryExtractError> {
        Ok(limit.0)
    }

    #[get("/dynamic-provider-default")]
    async fn dynamic_provider_default(limit: Depends<DynamicLimit>) -> Json<u16> {
        Json(limit.into_inner().0)
    }

    #[test]
    fn dynamic_provider_defaults_need_no_serialization_or_schema_and_are_lazy() {
        PROVIDER_DEFAULT_CALLS.store(0, Ordering::SeqCst);
        assert_eq!(dynamic_limit(UndocumentedLimit(7)).unwrap(), 7);
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(dynamic_provider_default_route())
            .build();
        assert!(app.openapi_spec().is_some());
        let client = TestClient::new(app);
        assert_eq!(client.get("/openapi.json").send().status_code(), 200);
        assert_eq!(
            client
                .get("/dynamic-provider-default?limit=9")
                .send()
                .json::<u16>()
                .unwrap(),
            9
        );
        assert_eq!(
            client
                .get("/dynamic-provider-default?limit=invalid")
                .send()
                .status_code(),
            422
        );
        assert_eq!(PROVIDER_DEFAULT_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(
            client
                .get("/dynamic-provider-default")
                .send()
                .json::<u16>()
                .unwrap(),
            31
        );
        assert_eq!(PROVIDER_DEFAULT_CALLS.load(Ordering::SeqCst), 1);
    }

    type FullWidth = u64;

    #[get("/wide-query-defaults")]
    async fn wide_defaults(
        #[query(default = 18_446_744_073_709_551_615)] full: FullWidth,
        #[query(default = 340_282_366_920_938_463_463_374_607_431_768_211_455)] wider: u128,
    ) -> Json<[String; 2]> {
        Json([full.to_string(), wider.to_string()])
    }

    #[test]
    fn wide_query_defaults_keep_exact_values_and_use_declared_type_metadata() {
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(wide_defaults_route())
            .build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        assert_eq!(
            parameter(&spec, "/wide-query-defaults", "full")["schema"]["default"],
            json!(u64::MAX)
        );
        let wider = parameter(&spec, "/wide-query-defaults", "wider");
        assert_eq!(wider["required"], false);
        assert_eq!(
            wider["schema"].get("default").cloned(),
            serde_json::to_value(u128::MAX).ok()
        );
        let client = TestClient::new(app);
        assert_eq!(
            client
                .get("/wide-query-defaults")
                .send()
                .json::<[String; 2]>()
                .unwrap(),
            [u64::MAX.to_string(), u128::MAX.to_string()]
        );
        assert_eq!(
            client
                .get("/wide-query-defaults?full=0&wider=0")
                .send()
                .json::<[String; 2]>()
                .unwrap(),
            ["0".to_owned(), "0".to_owned()]
        );
    }

    #[derive(Deserialize)]
    struct UndocumentedElement;

    #[depends(provider = EmptyArray)]
    fn empty_array(
        #[query(alias = "items", default = [])] items: [UndocumentedElement; 0],
    ) -> Result<usize, QueryExtractError> {
        Ok(items.len())
    }

    #[get("/empty-array-default")]
    async fn empty_array_default(items: Depends<EmptyArray>) -> Json<usize> {
        Json(items.into_inner().0)
    }

    #[get("/empty-array-default/shared")]
    async fn shared_empty_array_default(
        #[query(alias = "items")] direct: Option<u16>,
        items: Depends<EmptyArray>,
    ) -> Json<(Option<u16>, usize)> {
        Json((direct, items.into_inner().0))
    }

    #[test]
    fn empty_array_defaults_preserve_schema_less_provider_fallback() {
        assert_eq!(empty_array([]).unwrap(), 0);
        let app = App::builder()
            .openapi(OpenApiConfig::new())
            .route_entry(empty_array_default_route())
            .route_entry(shared_empty_array_default_route())
            .build();
        let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
        let items = parameter(&spec, "/empty-array-default/shared", "items");
        assert_eq!(items["required"], false);
        assert_eq!(items["schema"]["type"], "integer");
        assert!(items["schema"].get("default").is_none());
        let client = TestClient::new(app);
        assert_eq!(
            client
                .get("/empty-array-default")
                .send()
                .json::<usize>()
                .unwrap(),
            0
        );
        assert_eq!(
            client
                .get("/empty-array-default/shared")
                .send()
                .json::<(Option<u16>, usize)>()
                .unwrap(),
            (None, 0)
        );
        assert_eq!(
            client
                .get("/empty-array-default?items=1")
                .send()
                .status_code(),
            422
        );
    }

    mod shadowed_conversion {
        use super::*;

        static CALLS: AtomicUsize = AtomicUsize::new(0);

        trait ToOwned {
            fn to_owned(self) -> u16;
        }

        impl ToOwned for &str {
            fn to_owned(self) -> u16 {
                CALLS.fetch_add(1, Ordering::SeqCst);
                73
            }
        }

        #[get("/shadowed-query-default")]
        async fn shadowed_default(
            #[query(default = "literal".to_owned())] value: u16,
        ) -> Json<u16> {
            Json(value)
        }

        #[test]
        fn literal_method_defaults_never_run_during_build_or_documentation() {
            CALLS.store(0, Ordering::SeqCst);
            let app = App::builder()
                .openapi(OpenApiConfig::new())
                .route_entry(shadowed_default_route())
                .build();
            let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
            let value = parameter(&spec, "/shadowed-query-default", "value");
            assert_eq!(value["required"], false);
            assert!(value["schema"].get("default").is_none());
            let client = TestClient::new(app);
            assert_eq!(client.get("/openapi.json").send().status_code(), 200);
            assert_eq!(
                client
                    .get("/shadowed-query-default?value=9")
                    .send()
                    .json::<u16>()
                    .unwrap(),
                9
            );
            assert_eq!(
                client
                    .get("/shadowed-query-default?value=invalid")
                    .send()
                    .status_code(),
                422
            );
            assert_eq!(CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(
                client
                    .get("/shadowed-query-default")
                    .send()
                    .json::<u16>()
                    .unwrap(),
                73
            );
            assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        }
    }
}
