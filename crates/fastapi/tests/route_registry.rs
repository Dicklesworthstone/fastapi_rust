//! Explicit route inventories through the public macro, application and service APIs.

#![forbid(unsafe_code)]
#![allow(clippy::unused_async, clippy::result_large_err)]

use fastapi_rust::core::docs::DocsConfig;
use fastapi_rust::core::middleware::ControlFlow;
use fastapi_rust::core::{BoxFuture, Handler, Middleware};
use fastapi_rust::prelude::*;
use fastapi_rust::testing::TestClient;
use fastapi_rust::{IncludeConfig, OpenApiConfig, ResponseBody, Route, RouteAddError};
use serde_json::{Value, json};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};

mod handlers {
    use super::*;

    #[derive(Debug, Serialize, Deserialize, JsonSchema)]
    pub struct Item {
        pub id: u64,
        pub multiplier: u64,
    }

    #[derive(Debug, Serialize, Deserialize, JsonSchema)]
    pub struct TypedParams {
        pub item_id: i64,
        pub ratio: f64,
        pub token: String,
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

    #[put("/{id}", operation_id = "replace_item")]
    pub async fn replace(Path(id): Path<u64>, Json(mut item): Json<Item>) -> Json<Item> {
        item.id = id;
        Json(item)
    }

    #[patch("/{id}", operation_id = "patch_item")]
    pub async fn patch(Path(id): Path<u64>, #[query] multiplier: Option<u64>) -> Json<Item> {
        Json(Item {
            id,
            multiplier: multiplier.unwrap_or(10),
        })
    }

    #[get("/me", operation_id = "current_item")]
    pub async fn current() -> Json<Item> {
        Json(Item {
            id: 99,
            multiplier: 1,
        })
    }

    #[head("/me", operation_id = "head_current_item")]
    pub async fn head_current() -> Response {
        Response::ok().header("x-explicit-head", b"me".to_vec())
    }

    #[get(
        "/typed/{item_id:int}/ratio/{ratio:float}/token/{token:uuid}",
        operation_id = "typed_converters",
        tags = ["converters"]
    )]
    pub async fn typed_converters(
        #[path] item_id: i64,
        #[path] ratio: f64,
        #[path] token: String,
    ) -> Json<TypedParams> {
        Json(TypedParams {
            item_id,
            ratio,
            token,
        })
    }

    #[get("/files/{*filepath}", operation_id = "read_file", tags = ["files"])]
    pub async fn read_file(#[path] filepath: String) -> Json<String> {
        Json(filepath)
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

    #[get("/{id}")]
    pub async fn unbound_capture() -> &'static str {
        "never built"
    }

    #[get("/plain")]
    pub async fn missing_named_capture(#[path] item_id: u64) -> Json<u64> {
        Json(item_id)
    }

    #[get("/plain-grouped")]
    pub async fn missing_grouped_captures(Path(id): Path<u64>) -> Json<u64> {
        Json(id)
    }

    #[get("/{id}")]
    pub async fn pair_captures(Path((org_id, id)): Path<(u64, u64)>) -> Json<(u64, u64)> {
        Json((org_id, id))
    }
}

struct Marker {
    header_name: &'static str,
    header_value: &'static [u8],
}

impl Marker {
    const fn new(header_name: &'static str, header_value: &'static [u8]) -> Self {
        Self {
            header_name,
            header_value,
        }
    }
}

impl Middleware for Marker {
    fn before<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        if req.headers().get("x-short-circuit") == Some(b"block".as_slice()) {
            return Box::pin(async {
                ControlFlow::Break(
                    Response::with_status(StatusCode::FORBIDDEN)
                        .header("x-blocked-by", b"middleware".to_vec()),
                )
            });
        }
        Box::pin(async { ControlFlow::Continue })
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _request: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        let name = self.header_name;
        let value = self.header_value.to_vec();
        Box::pin(async move { response.header(name, value) })
    }
}

fn nested_application(collection: bool) -> App {
    let items = APIRouter::new().prefix("/items").tags(vec!["catalog"]);
    let items = if collection {
        items.routes(routes![
            handlers::read,
            handlers::create,
            handlers::replace,
            handlers::patch,
            handlers::current,
            handlers::head_current,
        ])
    } else {
        items
            .route_entry(handlers::read_route())
            .route_entry(handlers::create_route())
            .route_entry(handlers::replace_route())
            .route_entry(handlers::patch_route())
            .route_entry(handlers::current_route())
            .route_entry(handlers::head_current_route())
    };
    let extras = if collection {
        APIRouter::new().routes(routes![handlers::typed_converters, handlers::read_file])
    } else {
        APIRouter::new()
            .route_entry(handlers::typed_converters_route())
            .route_entry(handlers::read_file_route())
    };
    let guard = RouterDependency::new("asset-guard", |_ctx, req| {
        let forbidden = req.headers().get("x-deny-asset") == Some(b"1".as_slice());
        async move {
            if forbidden {
                Err(Response::with_status(StatusCode::UNAUTHORIZED))
            } else {
                Ok(())
            }
        }
    });
    let v1 = APIRouter::new()
        .prefix("/v1")
        .include_router(items)
        .include_router_with_config(
            extras,
            IncludeConfig::new()
                .prefix("/assets")
                .tags(vec!["media"])
                .dependency(guard),
        );
    let api = APIRouter::new().prefix("/api").include_router(v1);
    App::builder()
        .include_router(api)
        .middleware(Marker::new("x-registry", b"explicit"))
        .middleware(Marker::new("x-layer", b"inner"))
        .openapi(
            OpenApiConfig::new()
                .title("Registry Audit")
                .version("1.0.0"),
        )
        .require_routes()
        .try_build()
        .expect("valid explicit route collection")
}

#[test]
fn explicit_inventory_preserves_nested_openapi_and_reverse_routing() {
    let app = nested_application(true);
    assert_eq!(
        app.routes().collect::<Vec<_>>(),
        [
            (Method::Get, "/api/v1/items/{id}"),
            (Method::Post, "/api/v1/items/"),
            (Method::Put, "/api/v1/items/{id}"),
            (Method::Patch, "/api/v1/items/{id}"),
            (Method::Get, "/api/v1/items/me"),
            (Method::Head, "/api/v1/items/me"),
            (
                Method::Get,
                "/api/v1/assets/typed/{item_id:int}/ratio/{ratio:float}/token/{token:uuid}"
            ),
            (Method::Get, "/api/v1/assets/files/{*filepath}"),
            (Method::Get, "/openapi.json"),
        ]
    );
    assert_eq!(
        app.url_for("read_item", &[("id", "42")], &[]).unwrap(),
        "/api/v1/items/42"
    );
    assert_eq!(
        app.url_for("read_file", &[("filepath", "docs/guide/intro.md")], &[])
            .unwrap(),
        "/api/v1/assets/files/docs/guide/intro.md"
    );

    let expected = nested_application(false);
    // Single source of truth must emit byte-for-byte identical OpenAPI JSON.
    assert_eq!(
        app.openapi_spec().unwrap(),
        expected.openapi_spec().unwrap()
    );

    let spec: Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    assert_eq!(spec["paths"].as_object().unwrap().len(), 5);
    let read = &spec["paths"]["/api/v1/items/{id}"]["get"];
    assert_eq!(read["operationId"], "read_item");
    assert_eq!(read["tags"], json!(["catalog", "items"]));
    assert!(
        read["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|parameter| parameter["name"] == "id" && parameter["in"] == "path")
    );
    assert!(
        read["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|parameter| parameter["name"] == "multiplier" && parameter["in"] == "query")
    );
    assert!(read["responses"].get("422").is_some());
    assert!(spec["components"]["schemas"].get("Item").is_some());
    assert!(spec["components"]["schemas"].get("TypedParams").is_some());
    assert!(
        spec["paths"]["/api/v1/items/"]["post"]["responses"]
            .get("201")
            .is_some()
    );
    let typed_path =
        &spec["paths"]["/api/v1/assets/typed/{item_id}/ratio/{ratio}/token/{token}"]["get"];
    assert_eq!(typed_path["operationId"], "typed_converters");
    assert_eq!(typed_path["tags"], json!(["media", "converters"]));
    let wildcard_path = &spec["paths"]["/api/v1/assets/files/{filepath}"]["get"];
    assert_eq!(wildcard_path["operationId"], "read_file");
    assert_eq!(wildcard_path["tags"], json!(["media", "files"]));

    let client = TestClient::new(app);
    assert_eq!(
        client.get("/openapi.json").send().json::<Value>().unwrap(),
        spec
    );
}

#[test]
fn explicit_inventory_matches_individual_dispatch_and_errors() {
    let explicit = TestClient::new(nested_application(true));
    let individual = TestClient::new(nested_application(false));
    let uuid = "550e8400-e29b-41d4-a716-446655440000";
    let typed_ok = format!("/api/v1/assets/typed/42/ratio/2.5/token/{uuid}");
    let typed_bad_int = format!("/api/v1/assets/typed/abc/ratio/2.5/token/{uuid}");
    let typed_bad_uuid = "/api/v1/assets/typed/42/ratio/2.5/token/not-a-uuid";

    for (path, status) in [
        ("/api/v1/items/42?multiplier=3", 200),
        ("/api/v1/items/me", 200),
        ("/api/v1/items/0", 404),
        ("/api/v1/items/invalid", 422),
        ("/api/v1/items/42?multiplier=invalid", 422),
        (typed_ok.as_str(), 200),
        (typed_bad_int.as_str(), 404),
        (typed_bad_uuid, 404),
        ("/api/v1/assets/files/nested/dir/report.txt", 200),
        ("/not-selected", 404),
    ] {
        let actual = explicit.get(path).send();
        let expected_resp = individual.get(path).send();
        assert_eq!(actual.status_code(), status, "{path}");
        assert_eq!(actual.status(), expected_resp.status(), "{path}");
        assert_eq!(actual.bytes(), expected_resp.bytes(), "{path}");
        assert_eq!(actual.header_str("x-registry"), Some("explicit"), "{path}");
        assert_eq!(actual.header_str("x-layer"), Some("inner"), "{path}");
    }

    assert_eq!(
        explicit
            .get("/api/v1/items/42?multiplier=3")
            .send()
            .json::<Value>()
            .unwrap(),
        json!({"id": 42, "multiplier": 3})
    );
    assert_eq!(
        explicit.get(&typed_ok).send().json::<Value>().unwrap(),
        json!({"item_id": 42, "ratio": 2.5, "token": uuid})
    );
    assert_eq!(
        explicit
            .get("/api/v1/assets/files/nested/dir/report.txt")
            .send()
            .json::<String>()
            .unwrap(),
        "nested/dir/report.txt"
    );
}

#[test]
fn explicit_inventory_preserves_methods_dependencies_and_middleware() {
    let explicit = TestClient::new(nested_application(true));

    // Nested router dependency guard applies to assets routes only.
    let guarded = explicit
        .get("/api/v1/assets/files/secret.txt")
        .header("x-deny-asset", "1")
        .send();
    assert_eq!(guarded.status_code(), 401);
    assert_eq!(
        explicit
            .get("/api/v1/items/me")
            .header("x-deny-asset", "1")
            .send()
            .status_code(),
        200
    );

    let created = explicit
        .post("/api/v1/items/")
        .json(&json!({"id": 7, "multiplier": 2}))
        .send();
    assert_eq!(created.status_code(), 201);
    assert_eq!(
        created.json::<Value>().unwrap(),
        json!({"id": 7, "multiplier": 2})
    );

    let replaced = explicit
        .put("/api/v1/items/12")
        .json(&json!({"id": 1, "multiplier": 5}))
        .send();
    assert_eq!(replaced.status_code(), 200);
    assert_eq!(
        replaced.json::<Value>().unwrap(),
        json!({"id": 12, "multiplier": 5})
    );

    let patched = explicit.patch("/api/v1/items/12?multiplier=9").send();
    assert_eq!(patched.status_code(), 200);
    assert_eq!(
        patched.json::<Value>().unwrap(),
        json!({"id": 12, "multiplier": 9})
    );

    // Middleware short-circuit runs before route dispatch.
    let blocked = explicit
        .get("/api/v1/items/me")
        .header("x-short-circuit", "block")
        .send();
    assert_eq!(blocked.status_code(), 403);
    assert_eq!(blocked.header_str("x-blocked-by"), Some("middleware"));
    assert_eq!(blocked.header_str("x-registry"), Some("explicit"));

    // Implicit HEAD fallback vs explicit HEAD, plus 405 and automatic OPTIONS.
    let head = explicit.head("/api/v1/items/42").send();
    assert_eq!(head.status_code(), 200);
    assert!(head.bytes().is_empty());
    let explicit_head = explicit.head("/api/v1/items/me").send();
    assert_eq!(explicit_head.status_code(), 200);
    assert_eq!(explicit_head.header_str("x-explicit-head"), Some("me"));
    assert!(explicit_head.bytes().is_empty());

    let denied = explicit.delete("/api/v1/items/42").send();
    assert_eq!(denied.status_code(), 405);
    assert_eq!(denied.header_str("allow"), Some("GET, HEAD, PUT, PATCH"));
    assert_eq!(denied.header_str("x-registry"), Some("explicit"));
    let options = explicit.options("/api/v1/items/42").send();
    assert_eq!(options.status_code(), 204);
    assert_eq!(
        options.header_str("allow"),
        Some("GET, HEAD, PUT, PATCH, OPTIONS")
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
        .middleware(Marker::new("x-registry", b"explicit"))
        .require_routes()
        .try_build()
        .unwrap();
    let service: &dyn Handler = &app;
    let context = RequestContext::new(Cx::for_testing(), 1701);
    let mut request = Request::new(Method::Get, "/context");
    let response = ready(service.call(&context, &mut request));
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .iter()
            .any(|(name, value)| name == "x-registry" && value == b"explicit")
    );
    let (_, _, ResponseBody::Bytes(body)) = response.into_parts() else {
        panic!("typed JSON response")
    };
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!([1701, true])
    );

    // Caller's service also sees router 405 and automatic OPTIONS without any listener/runtime.
    let mut denied_req = Request::new(Method::Delete, "/context");
    let denied = ready(service.call(&context, &mut denied_req));
    assert_eq!(denied.status(), StatusCode::METHOD_NOT_ALLOWED);
    let mut options_req = Request::new(Method::Options, "/context");
    let options = ready(service.call(&context, &mut options_req));
    assert_eq!(options.status(), StatusCode::NO_CONTENT);
}

#[test]
fn deterministic_route_inventory_and_openapi_snapshot() {
    let first = nested_application(true);
    let second = nested_application(true);
    let routes_a: Vec<(String, String)> = first
        .routes()
        .map(|(method, path)| (method.as_str().to_owned(), path.to_owned()))
        .collect();
    let routes_b: Vec<(String, String)> = second
        .routes()
        .map(|(method, path)| (method.as_str().to_owned(), path.to_owned()))
        .collect();
    assert_eq!(routes_a, routes_b);

    let spec_a = first.openapi_spec().expect("openapi enabled");
    let spec_b = second.openapi_spec().expect("openapi enabled");
    assert_eq!(
        spec_a, spec_b,
        "OpenAPI JSON serialization must be byte-for-byte deterministic"
    );

    if std::env::var_os("FASTAPI_PRINT_INVENTORY").is_some() {
        let inventory = json!({
            "routes": routes_a,
            "openapi": serde_json::from_str::<Value>(spec_a).unwrap(),
        });
        println!("ROUTE_INVENTORY_BEGIN");
        println!("{}", serde_json::to_string_pretty(&inventory).unwrap());
        println!("ROUTE_INVENTORY_END");
    }
}

fn assert_build_fails_before_startup(
    builder: AppBuilder,
    expected_substring: &str,
    check: impl FnOnce(&AppBuildError),
) {
    let started = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&started);
    let error = builder
        .on_startup(move || {
            flag.store(true, Ordering::SeqCst);
            Ok(())
        })
        .try_build()
        .expect_err("invalid route configuration must fail before startup");
    check(&error);
    let message = error.to_string();
    assert!(
        message.contains(expected_substring),
        "expected error '{message}' to contain '{expected_substring}'"
    );
    assert!(
        !started.load(Ordering::SeqCst),
        "startup hooks must not execute when route validation fails"
    );
}

#[test]
fn required_empty_registry_fails_before_startup_and_dispatch() {
    let empty: [RouteEntry; 0] = routes![];
    assert!(App::builder().routes(empty).try_build().is_ok());

    assert_build_fails_before_startup(
        App::builder().routes(routes![]).require_routes(),
        "at least one user route",
        |error| assert!(matches!(error, AppBuildError::EmptyRoutes)),
    );

    assert_build_fails_before_startup(
        App::builder()
            .openapi(OpenApiConfig::new())
            .enable_docs(DocsConfig::default())
            .routes(routes![])
            .require_routes(),
        "at least one user route",
        |error| assert!(matches!(error, AppBuildError::EmptyRoutes)),
    );

    assert_build_fails_before_startup(
        App::builder()
            .include_router(APIRouter::new().prefix("/api/v1"))
            .require_routes(),
        "at least one user route",
        |error| assert!(matches!(error, AppBuildError::EmptyRoutes)),
    );

    let docs_only = App::builder().openapi(OpenApiConfig::new()).build();
    assert_build_fails_before_startup(
        App::builder()
            .mount("/docs-only", docs_only)
            .require_routes(),
        "at least one user route",
        |error| assert!(matches!(error, AppBuildError::EmptyRoutes)),
    );
}

#[test]
fn duplicate_routes_and_docs_collisions_fail_before_startup() {
    assert_build_fails_before_startup(
        App::builder().routes(routes![handlers::read, handlers::read]),
        "/{id}",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::Route {
                    source: RouteAddError::Conflict(_)
                }
            ));
        },
    );

    assert_build_fails_before_startup(
        App::builder()
            .include_router(
                APIRouter::new()
                    .prefix("/items")
                    .routes(routes![handlers::read]),
            )
            .include_router(
                APIRouter::new()
                    .prefix("/items")
                    .routes(routes![handlers::read]),
            ),
        "/items/{id}",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::Route {
                    source: RouteAddError::Conflict(_)
                }
            ));
        },
    );

    assert_build_fails_before_startup(
        App::builder()
            .get("/openapi.json", |_, _| std::future::ready(Response::ok()))
            .openapi(OpenApiConfig::new()),
        "/openapi.json",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::Route {
                    source: RouteAddError::Conflict(_)
                }
            ));
        },
    );
    assert_build_fails_before_startup(
        App::builder()
            .get("/docs", |_, _| std::future::ready(Response::ok()))
            .openapi(OpenApiConfig::new())
            .enable_docs(DocsConfig::default()),
        "/docs",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::Route {
                    source: RouteAddError::Conflict(_)
                }
            ));
        },
    );
}

#[test]
fn ambiguous_http_and_websocket_routes_fail_before_startup() {
    for (first, second) in [
        ("/items/{id}", "/items/{slug}"),
        ("/items/{id:int}", "/items/{id:uuid}"),
        ("/files/{name}", "/files/{*path}"),
        ("/files/{*path}", "/files/{id}/details"),
        ("/files/{*a}", "/files/{b:path}"),
    ] {
        assert_build_fails_before_startup(
            App::builder()
                .get(first, |_, _| std::future::ready(Response::ok()))
                .get(second, |_, _| std::future::ready(Response::ok())),
            second,
            |error| {
                assert!(
                    matches!(
                        error,
                        AppBuildError::Route {
                            source: RouteAddError::Conflict(_)
                        }
                    ),
                    "expected conflict for {first} vs {second}, got {error:?}"
                );
            },
        );
    }

    assert_build_fails_before_startup(
        App::builder()
            .websocket("/live/{id}", |_, _, _| async { Ok(()) })
            .websocket("/live/{slug}", |_, _, _| async { Ok(()) }),
        "WebSocket",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::WebSocketRoute {
                    source: RouteAddError::Conflict(_)
                }
            ));
        },
    );
}

#[test]
fn invalid_path_syntax_and_nested_prefix_parameters_fail_before_startup() {
    for (path, expected_msg) in [
        ("/items/{id:bogus}", "unknown converter 'bogus'"),
        ("/orgs/{id}/items/{id}", "duplicate path parameter 'id'"),
        ("/files/{*rest}/more", "must be the final segment"),
        ("/files/{rest:path}/more", "must be the final segment"),
        ("/files/{*rest}/", "must be the final segment"),
        (
            "/items/{id",
            "parameter braces must enclose a complete segment",
        ),
        (
            "/items/pre{id}",
            "parameter braces must enclose a complete segment",
        ),
        ("/items/{{id}}", "nested or repeated parameter braces"),
        ("/items/{123}", "invalid parameter name '123'"),
        ("/items/{}", "invalid parameter name ''"),
        ("items/{id}", "nonempty route paths must start with '/'"),
    ] {
        assert_build_fails_before_startup(
            App::builder().get(path, |_, _| std::future::ready(Response::ok())),
            expected_msg,
            |error| {
                assert!(
                    matches!(
                        error,
                        AppBuildError::Route {
                            source: RouteAddError::InvalidPath(_)
                        }
                    ),
                    "expected InvalidPath for {path}, got {error:?}"
                );
            },
        );
    }

    assert_build_fails_before_startup(
        App::builder().include_router(
            APIRouter::new()
                .prefix("/orgs/{id}")
                .routes(routes![handlers::read]),
        ),
        "duplicate path parameter 'id'",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::Route {
                    source: RouteAddError::InvalidPath(_)
                }
            ));
        },
    );
    assert_build_fails_before_startup(
        App::builder().include_router(
            APIRouter::new()
                .prefix("/files/{*rest}")
                .routes(routes![handlers::read]),
        ),
        "must be the final segment",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::Route {
                    source: RouteAddError::InvalidPath(_)
                }
            ));
        },
    );
    // Malformed prefix with a tuple Path extractor must report InvalidPath, not PathTupleArity.
    assert_build_fails_before_startup(
        App::builder().include_router(
            APIRouter::new()
                .prefix("/orgs/{unclosed")
                .routes(routes![handlers::pair_captures]),
        ),
        "parameter braces must enclose a complete segment",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::Route {
                    source: RouteAddError::InvalidPath(_)
                }
            ));
        },
    );
}

#[test]
fn invalid_handler_parameter_bindings_and_metadata_drift_fail_before_startup() {
    assert_build_fails_before_startup(
        App::builder().routes(routes![handlers::unbound_capture]),
        "unbound path parameter 'id'",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::UnboundPathParameter { name, .. } if name == "id"
            ));
        },
    );
    assert_build_fails_before_startup(
        App::builder().routes(routes![handlers::missing_named_capture]),
        "no path parameter 'item_id'",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::MissingPathParameter { name, .. } if name == "item_id"
            ));
        },
    );
    assert_build_fails_before_startup(
        App::builder().routes(routes![handlers::missing_grouped_captures]),
        "grouped Path input",
        |error| assert!(matches!(error, AppBuildError::MissingPathParameters { .. })),
    );
    assert_build_fails_before_startup(
        App::builder().routes(routes![handlers::pair_captures]),
        "expects 2",
        |error| {
            assert!(matches!(
                error,
                AppBuildError::PathTupleArity {
                    expected: 2,
                    actual: 1,
                    ..
                }
            ));
        },
    );

    let mut drifted = RouteEntry::from_route(Route::new(Method::Get, "/orig/{id}"), |_, _| {
        Box::pin(std::future::ready(Response::ok()))
    });
    drifted.path = "/changed/{id}".to_owned();
    assert_build_fails_before_startup(App::builder().route_entry(drifted), "/orig/{id}", |error| {
        assert!(matches!(error, AppBuildError::RouteMetadataMismatch { .. }));
    });
}
