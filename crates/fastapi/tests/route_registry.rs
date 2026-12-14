//! Explicit route inventories through the public macro, application and service APIs.

#![forbid(unsafe_code)]
#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::core::{BoxFuture, Handler, Middleware};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{OpenApiConfig, ResponseBody};
use serde_json::{Value, json};
use std::future::Future;
use std::task::{Context, Poll, Waker};

mod handlers {
    use super::*;

    #[derive(Debug, Serialize, Deserialize, JsonSchema)]
    pub struct Item {
        pub id: u64,
        pub multiplier: u64,
    }

    #[get("/{id}", operation_id = "read_item", tags = ["items"])]
    pub async fn read(
        Path(id): Path<u64>,
        #[query] multiplier: Option<u64>,
    ) -> Result<Json<Item>, HttpError> {
        if id == 0 {
            return Err(HttpError::not_found());
        }
        Ok(Json(Item {
            id,
            multiplier: multiplier.unwrap_or(1),
        }))
    }

    #[post("/", status_code = 201, operation_id = "create_item")]
    pub async fn create(Json(item): Json<Item>) -> Json<Item> {
        Json(item)
    }

    #[get("/me", operation_id = "current_item")]
    pub async fn current() -> Json<Item> {
        Json(Item {
            id: 99,
            multiplier: 1,
        })
    }

    #[get("/context")]
    pub async fn context(ctx: &RequestContext, cx: &Cx) -> Json<(u64, bool)> {
        Json((ctx.request_id(), std::ptr::eq(ctx.cx(), cx)))
    }

    #[get("/raw-identifier")]
    pub async fn r#type() -> &'static str {
        "raw handler"
    }

    #[get("/not-selected")]
    pub async fn not_selected() -> &'static str {
        "only reachable when explicitly included"
    }
}

struct Marker;

impl Middleware for Marker {
    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _request: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move { response.header("x-registry", b"explicit".to_vec()) })
    }
}

fn nested_application(collection: bool) -> App {
    let items = APIRouter::new().prefix("/items").tags(vec!["catalog"]);
    let items = if collection {
        items.routes(routes![handlers::read, handlers::create, handlers::current])
    } else {
        items
            .route_entry(handlers::read_route())
            .route_entry(handlers::create_route())
            .route_entry(handlers::current_route())
    };
    let api = APIRouter::new()
        .prefix("/api")
        .include_router(APIRouter::new().prefix("/v1").include_router(items));
    App::builder()
        .include_router(api)
        .middleware(Marker)
        .openapi(OpenApiConfig::new())
        .require_routes()
        .try_build()
        .expect("valid explicit route collection")
}

#[test]
fn explicit_inventory_preserves_nested_dispatch_methods_errors_and_openapi() {
    let app = nested_application(true);
    assert_eq!(
        app.routes().take(3).collect::<Vec<_>>(),
        [
            (Method::Get, "/api/v1/items/{id}"),
            (Method::Post, "/api/v1/items/"),
            (Method::Get, "/api/v1/items/me"),
        ]
    );
    assert_eq!(
        app.url_for("read_item", &[("id", "42")], &[]).unwrap(),
        "/api/v1/items/42"
    );
    let expected = nested_application(false);
    let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    assert_eq!(
        spec,
        serde_json::from_str::<Value>(expected.openapi_spec().unwrap()).unwrap()
    );
    assert_eq!(spec["paths"].as_object().unwrap().len(), 3);
    let read = &spec["paths"]["/api/v1/items/{id}"]["get"];
    assert_eq!(read["operationId"], "read_item");
    assert_eq!(read["tags"], json!(["catalog", "items"]));
    assert!(
        read["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|parameter| { parameter["name"] == "id" && parameter["in"] == "path" })
    );
    assert!(
        read["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|parameter| { parameter["name"] == "multiplier" && parameter["in"] == "query" })
    );
    assert!(read["responses"].get("422").is_some());
    assert!(spec["components"]["schemas"].get("Item").is_some());
    assert!(
        spec["paths"]["/api/v1/items/"]["post"]["responses"]
            .get("201")
            .is_some()
    );

    let explicit = TestClient::new(app);
    let individual = TestClient::new(expected);
    for (path, status) in [
        ("/api/v1/items/42?multiplier=3", 200),
        ("/api/v1/items/me", 200),
        ("/api/v1/items/0", 404),
        ("/api/v1/items/invalid", 422),
        ("/api/v1/items/42?multiplier=invalid", 422),
        ("/not-selected", 404),
    ] {
        let actual = explicit.get(path).send();
        let expected = individual.get(path).send();
        assert_eq!(actual.status_code(), status, "{path}");
        assert_eq!(actual.status(), expected.status(), "{path}");
        assert_eq!(actual.bytes(), expected.bytes(), "{path}");
        assert_eq!(actual.header_str("x-registry"), Some("explicit"));
    }
    let item: Value = explicit
        .get("/api/v1/items/42?multiplier=3")
        .send()
        .json()
        .unwrap();
    assert_eq!(item, json!({"id": 42, "multiplier": 3}));
    let created = explicit
        .post("/api/v1/items/")
        .json(&json!({"id": 7, "multiplier": 2}))
        .send();
    assert_eq!(created.status_code(), 201);
    assert_eq!(
        created.json::<Value>().unwrap(),
        json!({"id": 7, "multiplier": 2})
    );
    let head = explicit.head("/api/v1/items/42").send();
    assert_eq!(head.status_code(), 200);
    assert!(head.bytes().is_empty());
    let denied = explicit.delete("/api/v1/items/42").send();
    assert_eq!(denied.status_code(), 405);
    assert_eq!(denied.header_str("allow"), Some("GET, HEAD"));
    let options = explicit.options("/api/v1/items/42").send();
    assert_eq!(options.status_code(), 204);
    assert_eq!(options.header_str("allow"), Some("GET, HEAD, OPTIONS"));
    assert_eq!(
        explicit
            .get("/openapi.json")
            .send()
            .json::<Value>()
            .unwrap(),
        spec
    );
}

#[test]
fn collections_are_ordered_app_local_and_support_raw_handler_names() {
    let entries = routes![self::handlers::r#type, crate::handlers::current];
    assert_eq!(entries.len(), 2);
    let app = App::builder().routes(entries).require_routes().build();
    assert_eq!(
        app.routes().collect::<Vec<_>>(),
        [(Method::Get, "/raw-identifier"), (Method::Get, "/me")]
    );
    let first = TestClient::new(app);
    let second = TestClient::new(
        App::builder()
            .routes(routes![handlers::not_selected])
            .require_routes()
            .build(),
    );
    assert_eq!(first.get("/raw-identifier").send().text(), "raw handler");
    assert_eq!(first.get("/not-selected").send().status_code(), 404);
    assert_eq!(second.get("/raw-identifier").send().status_code(), 404);
    assert_eq!(second.get("/not-selected").send().status_code(), 200);
}

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("fixture handlers only use immediately ready operations"),
    }
}

#[test]
fn registered_handlers_run_in_the_callers_http_service_and_context() {
    let app = App::builder()
        .routes(routes![handlers::context])
        .middleware(Marker)
        .require_routes()
        .try_build()
        .unwrap();
    let service: &dyn Handler = &app;
    let context = RequestContext::new(Cx::for_testing(), 1701);
    let mut request = Request::new(Method::Get, "/context");
    let response = ready(service.call(&context, &mut request));
    assert_eq!(response.status(), StatusCode::OK);
    let (_, _, ResponseBody::Bytes(body)) = response.into_parts() else {
        panic!("typed JSON response")
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!([1701, true])
    );
}

#[test]
fn required_empty_and_duplicate_collections_fail_before_dispatch() {
    let empty: [RouteEntry; 0] = routes![];
    assert!(App::builder().routes(empty).try_build().is_ok());
    assert!(
        App::builder()
            .routes(routes![])
            .require_routes()
            .try_build()
            .is_err()
    );
    assert!(
        App::builder()
            .openapi(OpenApiConfig::new())
            .routes(routes![])
            .require_routes()
            .try_build()
            .is_err()
    );
    let duplicate = App::builder()
        .routes(routes![handlers::read, handlers::read])
        .try_build()
        .unwrap_err();
    assert!(duplicate.to_string().contains("/{id}"));
    let duplicate = App::builder()
        .include_router(
            APIRouter::new()
                .prefix("/items")
                .routes(routes![handlers::read]),
        )
        .include_router(
            APIRouter::new()
                .prefix("/items")
                .routes(routes![handlers::read]),
        )
        .try_build()
        .unwrap_err();
    assert!(duplicate.to_string().contains("/items/{id}"));
}
