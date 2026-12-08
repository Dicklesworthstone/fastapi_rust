//! HTTP preconditions protect application writes only when evaluated atomically.

#![allow(clippy::unused_async)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use std::sync::{Arc, Barrier, Mutex};

#[derive(Default)]
struct Resource {
    value: Option<String>,
    revision: u64,
    mutations: usize,
}

type SharedResource = Arc<Mutex<Resource>>;

fn tag(revision: u64) -> String {
    // The comma is an opaque ETag byte, not an entity-tag list separator.
    format!("\"revision,{revision}\"")
}

fn update(
    state: &SharedResource,
    conditions: &RequestPreconditions,
    value: String,
    require_match: bool,
) -> Response {
    let mut resource = state.lock().unwrap();
    // Normal resource checks precede precondition evaluation.
    if require_match && resource.value.is_none() {
        return Response::with_status(StatusCode::NOT_FOUND);
    }
    if require_match && !conditions.has_if_match() {
        return Response::with_status(StatusCode::PRECONDITION_REQUIRED)
            .header("Cache-Control", b"no-store".to_vec())
            .body_text("Read the current resource and retry with If-Match");
    }
    let existed = resource.value.is_some();
    let current = if existed {
        RepresentationValidators::existing()
            .with_etag(tag(resource.revision))
            .unwrap()
    } else {
        RepresentationValidators::absent()
    };
    if let Some(status) = conditions.evaluate(&current).status() {
        let response = Response::with_status(status).header("Cache-Control", b"no-store".to_vec());
        return if let Some(etag) = current.etag() {
            response.header("ETag", etag.to_vec())
        } else {
            response
        };
    }
    // The same lock still owns the snapshot: no other writer can change the
    // selected resource between the condition check and this mutation.
    resource.revision += 1;
    resource.mutations += 1;
    resource.value = Some(value.clone());
    Response::with_status(if existed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    })
    .with_etag(tag(resource.revision))
    .body_text(value)
}

#[patch("/resource")]
async fn update_resource(
    conditions: RequestPreconditions,
    Json(value): Json<String>,
    State(state): State<SharedResource>,
) -> Response {
    update(&state, &conditions, value, true)
}

#[post("/resource")]
async fn create_resource(
    conditions: RequestPreconditions,
    Json(value): Json<String>,
    State(state): State<SharedResource>,
) -> Response {
    update(&state, &conditions, value, false)
}

#[get("/resource")]
async fn read_resource(
    conditions: RequestPreconditions,
    State(state): State<SharedResource>,
) -> Response {
    let resource = state.lock().unwrap();
    let Some(value) = &resource.value else {
        return Response::with_status(StatusCode::NOT_FOUND);
    };
    let current_tag = tag(resource.revision);
    let current = RepresentationValidators::existing()
        .with_etag(&current_tag)
        .unwrap();
    match conditions.evaluate(&current) {
        PreconditionDecision::Proceed => Response::ok()
            .with_etag(current_tag)
            .body_text(value.clone()),
        PreconditionDecision::NotModified => Response::not_modified()
            .with_etag(current_tag)
            .header("Cache-Control", b"private, max-age=60".to_vec()),
        PreconditionDecision::PreconditionFailed => Response::precondition_failed()
            .with_etag(current_tag)
            .header("Cache-Control", b"no-store".to_vec()),
    }
}

#[post("/optional")]
async fn optional_conditions(conditions: Option<RequestPreconditions>) -> &'static str {
    let _ = conditions.expect("the parser produces an empty condition set when headers are absent");
    "parsed"
}

fn client_with_resource(resource: Resource) -> (TestClient<App>, SharedResource) {
    let state = Arc::new(Mutex::new(resource));
    let client = TestClient::new(
        App::builder()
            .state(Arc::clone(&state))
            .route_entry(update_resource_route())
            .route_entry(create_resource_route())
            .route_entry(read_resource_route())
            .build(),
    );
    (client, state)
}

#[test]
fn two_writers_with_the_same_validator_commit_exactly_one_update() {
    let (client, state) = client_with_resource(Resource {
        value: Some("initial".to_owned()),
        revision: 1,
        mutations: 0,
    });
    let read = client.get("/resource").send();
    let etag = read.header_str("etag").unwrap().to_owned();
    let gate = Arc::new(Barrier::new(2));
    let writers: Vec<_> = ["writer-a", "writer-b"]
        .into_iter()
        .map(|value| {
            let client = client.clone();
            let gate = Arc::clone(&gate);
            let etag = etag.clone();
            std::thread::spawn(move || {
                gate.wait();
                let response = client
                    .patch("/resource")
                    .header("If-Match", etag)
                    .json(&value)
                    .send();
                (
                    response.status(),
                    value.to_owned(),
                    response.header_str("etag").map(str::to_owned),
                )
            })
        })
        .collect();
    let outcomes: Vec<_> = writers
        .into_iter()
        .map(|writer| writer.join().unwrap())
        .collect();
    assert_eq!(
        outcomes
            .iter()
            .filter(|(status, _, _)| *status == StatusCode::OK)
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|(status, _, _)| *status == StatusCode::PRECONDITION_FAILED)
            .count(),
        1
    );
    let winner = outcomes
        .iter()
        .find(|(status, _, _)| *status == StatusCode::OK)
        .unwrap();
    let current = state.lock().unwrap();
    assert_eq!(current.mutations, 1);
    assert_eq!(current.revision, 2);
    assert_eq!(current.value.as_deref(), Some(winner.1.as_str()));
    assert_eq!(winner.2.as_deref(), Some("\"revision,2\""));
    drop(current);
    let stale = client
        .patch("/resource")
        .header("If-Match", etag)
        .json(&"stale")
        .send();
    assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(state.lock().unwrap().mutations, 1);
}

#[test]
fn if_none_match_wildcard_prevents_competing_initial_creates() {
    let (client, state) = client_with_resource(Resource::default());
    let gate = Arc::new(Barrier::new(2));
    let creators: Vec<_> = ["creator-a", "creator-b"]
        .into_iter()
        .map(|value| {
            let client = client.clone();
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                gate.wait();
                let response = client
                    .post("/resource")
                    .header("If-None-Match", "*")
                    .json(&value)
                    .send();
                (response.status(), value.to_owned())
            })
        })
        .collect();
    let outcomes: Vec<_> = creators
        .into_iter()
        .map(|creator| creator.join().unwrap())
        .collect();
    assert_eq!(
        outcomes
            .iter()
            .filter(|(status, _)| *status == StatusCode::CREATED)
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|(status, _)| *status == StatusCode::PRECONDITION_FAILED)
            .count(),
        1
    );
    let winner = outcomes
        .iter()
        .find(|(status, _)| *status == StatusCode::CREATED)
        .unwrap();
    let current = state.lock().unwrap();
    assert_eq!(current.mutations, 1);
    assert_eq!(current.revision, 1);
    assert_eq!(current.value.as_deref(), Some(winner.1.as_str()));
}

#[test]
fn routes_require_supplied_conditions_and_preserve_repeated_and_weak_tag_semantics() {
    let (client, state) = client_with_resource(Resource {
        value: Some("initial".to_owned()),
        revision: 1,
        mutations: 0,
    });
    let missing = client.patch("/resource").json(&"unconditional").send();
    assert_eq!(missing.status(), StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(missing.header_str("cache-control"), Some("no-store"));
    assert!(missing.text().contains("If-Match"));
    let weak = client
        .patch("/resource")
        .header("If-Match", "W/\"revision,1\"")
        .json(&"weak")
        .send();
    assert_eq!(weak.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(state.lock().unwrap().mutations, 0);
    let updated = client
        .patch("/resource")
        .header("If-Match", "\"revision,1\"")
        .header("if-match", "\"other\"")
        .json(&"updated")
        .send();
    assert_eq!(updated.status(), StatusCode::OK);
    assert_eq!(state.lock().unwrap().mutations, 1);
    let cached = client
        .get("/resource")
        .header("If-None-Match", "W/\"revision,2\"")
        .header("if-none-match", "\"other\"")
        .send();
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    assert!(cached.bytes().is_empty());
    let rejected_read = client
        .get("/resource")
        .header("If-Match", "\"old\"")
        .header("If-None-Match", "*")
        .send();
    assert_eq!(rejected_read.status(), StatusCode::PRECONDITION_FAILED);
    let (empty, _) = client_with_resource(Resource::default());
    assert_eq!(
        empty
            .get("/resource")
            .header("If-Match", "*")
            .send()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[test]
fn malformed_conditions_never_reach_mutation_or_disappear_through_optional_extraction() {
    let (client, state) = client_with_resource(Resource {
        value: Some("initial".to_owned()),
        revision: 1,
        mutations: 0,
    });
    for value in [
        "not quoted",
        "w/\"revision,1\"",
        "\"unterminated",
        "*, \"revision,1\"",
    ] {
        let response = client
            .patch("/resource")
            .header("If-Match", value)
            .json(&"bad")
            .send();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(response.header_str("cache-control"), Some("no-store"));
    }
    assert_eq!(state.lock().unwrap().mutations, 0);
    let optional = TestClient::new(
        App::builder()
            .exception_handler::<PreconditionError, _>(|_, error| {
                assert_eq!(error, PreconditionError::InvalidIfNoneMatch);
                Response::with_status(StatusCode::BAD_REQUEST)
                    .body_text("typed conditional rejection")
            })
            .route_entry(optional_conditions_route())
            .build(),
    );
    assert_eq!(optional.post("/optional").send().text(), "parsed");
    let rejected = optional
        .post("/optional")
        .header("If-None-Match", "bad")
        .send();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(rejected.text(), "typed conditional rejection");
}
