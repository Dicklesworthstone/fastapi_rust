//! Request-owned background work registered by dependencies and typed handlers.

#![deny(unreachable_code)]

use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use std::sync::{Arc, Mutex};

type Events = Arc<Mutex<Vec<String>>>;

#[derive(Clone)]
struct Audit;

impl FromDependency for Audit {
    type Error = std::convert::Infallible;

    async fn from_dependency(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let State(events) = State::<Events>::from_request(ctx, req).await.unwrap();
        req.background_tasks().add(move || {
            events.lock().unwrap().push("dependency".into());
        });
        Ok(Self)
    }
}

#[post("/jobs", status_code = 202)]
async fn submit(
    _audit: Depends<Audit>,
    tasks: BackgroundTasks,
    another: BackgroundTasks,
    State(events): State<Events>,
    Json(job): Json<String>,
) -> Json<usize> {
    let log = Arc::clone(&events);
    tasks.add_async(async move { log.lock().unwrap().push(job) });
    // A handler cannot run pending work before its response is delivered.
    another.execute_all().await;
    Json(events.lock().unwrap().len())
}

#[test]
fn typed_tasks_join_dependency_work_after_each_response() {
    let events = Events::default();
    let client = TestClient::new(
        App::builder()
            .state(Arc::clone(&events))
            .route_entry(submit_route())
            .build(),
    );
    for (prior, job) in [(0, "first"), (2, "second")] {
        let response = client.post("/jobs").json(&job).send();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(response.json::<usize>().unwrap(), prior);
    }
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["dependency", "first", "dependency", "second"]
    );
}
