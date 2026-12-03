//! Public application routing, including redirects, middleware and upgrades.

use std::sync::{Arc, Mutex};

use fastapi_core::extract::PathParams;
use fastapi_core::middleware::ControlFlow;
use fastapi_core::routing::TrailingSlashMode;
use fastapi_core::{
    APIRouter, App, AppConfig, BoxFuture, FromRequest, IncludeConfig, Method, Middleware,
    OpenApiConfig, Path, Request, RequestContext, Response, RouteEntry, StatusCode, TestClient,
};

fn named(name: &'static str) -> Response {
    Response::ok()
        .header("x-handler", name.as_bytes().to_vec())
        .body_text(name)
}

#[test]
fn strict_application_routes_keep_their_declared_terminal_slashes() {
    let app = App::builder()
        .get("/", |_, _| std::future::ready(named("root")))
        .get("/items", |_, _| std::future::ready(named("bare")))
        .get("/items/", |_, _| std::future::ready(named("slash")))
        .build();
    assert_eq!(app.config().trailing_slash_mode, TrailingSlashMode::Strict);
    let client = TestClient::new(app);
    for (path, expected) in [("/", "root"), ("/items", "bare"), ("/items/", "slash")] {
        assert_eq!(client.get(path).send().text(), expected);
    }
    for path in ["//", "/items//", "/missing/"] {
        assert_eq!(
            client.get(path).send().status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
}

#[test]
fn redirect_modes_are_one_way_308_and_preserve_methods() {
    for (mode, canonical, alternate, other_canonical, other_alternate) in [
        (
            TrailingSlashMode::Redirect,
            "/items",
            "/items/",
            "/other/",
            "/other",
        ),
        (
            TrailingSlashMode::RedirectWithSlash,
            "/items/",
            "/items",
            "/other",
            "/other/",
        ),
    ] {
        let client = TestClient::new(
            App::builder()
                .config(AppConfig::new().trailing_slash_mode(mode))
                .get("/", |_, _| std::future::ready(named("root")))
                .get(canonical, |_, _| std::future::ready(named("canonical")))
                .get(other_canonical, |_, _| {
                    std::future::ready(named("opposite"))
                })
                .build(),
        );
        assert_eq!(client.get(canonical).send().text(), "canonical");
        for method in [Method::Get, Method::Head, Method::Post, Method::Options] {
            let response = client.request(method, alternate).send();
            assert_eq!(
                response.status(),
                StatusCode::PERMANENT_REDIRECT,
                "{mode:?} {method:?}"
            );
            assert_eq!(response.header_str("location"), Some(canonical));
            assert_eq!(response.header("x-handler"), None);
        }
        assert_eq!(
            client.post(canonical).send().status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            client.get(other_alternate).send().status(),
            StatusCode::NOT_FOUND
        );
        let root = client.get("/").send();
        assert_eq!(root.text(), "root");
        assert_eq!(root.header("location"), None);
    }
}

#[test]
fn exact_path_405_options_and_head_fallback_precede_alternate_routes() {
    for mode in [
        TrailingSlashMode::Redirect,
        TrailingSlashMode::RedirectWithSlash,
        TrailingSlashMode::MatchBoth,
    ] {
        let client = TestClient::new(
            App::builder()
                .config(AppConfig::new().trailing_slash_mode(mode))
                .get("/items", |_, _| std::future::ready(named("get-bare")))
                .post("/items/", |_, _| std::future::ready(named("post-slash")))
                .get("/head", |_, _| std::future::ready(named("implicit-head")))
                .head("/head/", |_, _| std::future::ready(named("explicit-head")))
                .build(),
        );
        for (path, method, allow) in [
            ("/items", Method::Post, "GET, HEAD"),
            ("/items/", Method::Get, "POST"),
            ("/items/", Method::Head, "POST"),
        ] {
            let response = client.request(method, path).send();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.header_str("allow"), Some(allow));
            assert_eq!(response.header("location"), None);
        }
        for (path, allow) in [
            ("/items", "GET, HEAD, OPTIONS"),
            ("/items/", "POST, OPTIONS"),
        ] {
            let response = client.options(path).send();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert_eq!(response.header_str("allow"), Some(allow));
            assert_eq!(response.header("location"), None);
        }
        assert_eq!(
            client.head("/head").send().header_str("x-handler"),
            Some("implicit-head")
        );
        assert_eq!(
            client.head("/head/").send().header_str("x-handler"),
            Some("explicit-head")
        );
    }
}

#[derive(Clone)]
struct ObserveRouting(Arc<Mutex<Vec<String>>>);

impl Middleware for ObserveRouting {
    fn before<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        let id = req
            .get_extension::<PathParams>()
            .and_then(|params| params.get("id"));
        self.0
            .lock()
            .unwrap()
            .push(format!("before:{}:{}", req.path(), id.unwrap_or("none")));
        let result = if req.headers().contains("x-block") {
            ControlFlow::Break(Response::with_status(StatusCode::FORBIDDEN))
        } else {
            ControlFlow::Continue
        };
        Box::pin(std::future::ready(result))
    }

    fn after<'a>(
        &'a self,
        _ctx: &'a RequestContext,
        _req: &'a Request,
        response: Response,
    ) -> BoxFuture<'a, Response> {
        self.0
            .lock()
            .unwrap()
            .push(format!("after:{}", response.status().as_u16()));
        Box::pin(std::future::ready(
            response.header("x-routing-hook", b"yes".to_vec()),
        ))
    }
}

#[test]
fn match_both_keeps_original_request_and_canonical_metadata_with_typed_captures() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let entry = RouteEntry::new_boxed(Method::Get, "/users/{id:int}/", |ctx, req| {
        Box::pin(async move {
            let Path(id) = Path::<i64>::from_request(ctx, req).await.unwrap();
            Response::json(&serde_json::json!({
                "id": id, "path": req.path(), "target": req.raw_target(), "query": req.query(),
            }))
            .unwrap()
        })
    });
    let app = App::builder()
        .config(
            AppConfig::new()
                .root_path("/edge/")
                .trailing_slash_mode(TrailingSlashMode::MatchBoth),
        )
        .middleware(ObserveRouting(Arc::clone(&events)))
        .route_entry(entry)
        .openapi(OpenApiConfig::new())
        .build();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    let operation = spec["paths"]["/users/{id}/"]["get"]["operationId"]
        .as_str()
        .unwrap();
    assert_eq!(
        app.url_for(operation, &[("id", "42")], &[]).unwrap(),
        "/edge/users/42/"
    );
    assert!(spec["paths"].get("/users/{id}").is_none());
    assert!(
        app.routes()
            .any(|(method, path)| method == Method::Get && path == "/users/{id:int}/")
    );
    let client = TestClient::new(app);
    for target in ["/users/42?tag=a%2Fb", "/users/42/?tag=a%2Fb"] {
        let response = client.get(target).send();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.header("location"), None);
        assert_eq!(response.header_str("x-routing-hook"), Some("yes"));
        let body: serde_json::Value = response.json().unwrap();
        assert_eq!(body["id"], 42);
        assert_eq!(body["path"], target.split_once('?').unwrap().0);
        assert_eq!(body["target"], target);
        assert_eq!(body["query"], "tag=a%2Fb");
    }
    assert_eq!(
        *events.lock().unwrap(),
        [
            "before:/users/42:42",
            "after:200",
            "before:/users/42/:42",
            "after:200"
        ]
    );
    let options = client.options("/users/42").send();
    assert_eq!(options.status(), StatusCode::NO_CONTENT);
    assert_eq!(options.header_str("allow"), Some("GET, HEAD, OPTIONS"));
    assert_eq!(
        client.post("/users/42").send().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[test]
fn invalid_converters_and_missing_routes_do_not_redirect() {
    for (mode, canonical, invalid) in [
        (
            TrailingSlashMode::Redirect,
            "/users/{id:int}",
            "/users/nope/",
        ),
        (
            TrailingSlashMode::RedirectWithSlash,
            "/users/{id:int}/",
            "/users/nope",
        ),
        (
            TrailingSlashMode::MatchBoth,
            "/users/{id:int}/",
            "/users/nope",
        ),
    ] {
        let client = TestClient::new(
            App::builder()
                .config(AppConfig::new().trailing_slash_mode(mode))
                .get(canonical, |_, _| -> std::future::Ready<Response> {
                    panic!("invalid converter reached the handler")
                })
                .build(),
        );
        for path in [invalid, "/unknown/", "/users/"] {
            let response = client.get(path).send();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{mode:?} {path}");
            assert_eq!(response.header("location"), None);
        }
    }
}

#[test]
fn redirects_encode_decoded_paths_preserve_queries_and_use_the_configured_root() {
    let client = TestClient::new(
        App::builder()
            .config(
                AppConfig::new()
                    .root_path("/edge/")
                    .trailing_slash_mode(TrailingSlashMode::Redirect),
            )
            .get("/files/{name}", |_, _| std::future::ready(named("file")))
            .build(),
    );
    let response = client
        .get("/files/a%3Fb%23c%252F%20%C3%A9/?tag=a%2Fb&&empty=&next=%2F")
        .header("host", "attacker.example")
        .header("x-forwarded-prefix", "/wrong")
        .send();
    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        response.header_str("location"),
        Some("/edge/files/a%3Fb%23c%252F%20%C3%A9?tag=a%2Fb&&empty=&next=%2F")
    );
    assert_eq!(
        client.get("/files/report/?").send().header_str("location"),
        Some("/edge/files/report?")
    );
    assert_eq!(
        client
            .get("/files/%0D%0Aname/")
            .send()
            .header_str("location"),
        Some("/edge/files/%0D%0Aname")
    );
    let dot = client.get("/files/%2e%2e/").send();
    assert_eq!(dot.status(), StatusCode::NOT_FOUND);
    assert_eq!(dot.header("location"), None);

    let app = App::builder()
        .config(AppConfig::new().trailing_slash_mode(TrailingSlashMode::Redirect))
        .get("/{host}/files/{name}", |_, _| {
            std::future::ready(named("file"))
        })
        .build();
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    let mut request = Request::from_target(
        Method::Get,
        "//evil.example/files/report/?q=x\r\nHeader: injected#fragment",
    )
    .unwrap();
    request.set_raw_target("https://untrusted.example/unrelated");
    let response = futures_executor::block_on(app.handle(&ctx, &mut request));
    let location = response
        .headers()
        .iter()
        .find(|(name, _)| name == "location")
        .unwrap();
    assert_eq!(
        location.1,
        b"/%2Fevil.example/files/report?q=x%0D%0AHeader:%20injected%23fragment"
    );
}

#[test]
fn middleware_and_payload_limits_wrap_redirects() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let client = TestClient::new(
        App::builder()
            .config(AppConfig {
                max_body_size: 2,
                trailing_slash_mode: TrailingSlashMode::Redirect,
                ..AppConfig::default()
            })
            .middleware(ObserveRouting(Arc::clone(&events)))
            .get("/users/{id:int}", |_, _| std::future::ready(named("user")))
            .build(),
    );
    let redirect = client.get("/users/7/").send();
    assert_eq!(redirect.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(redirect.header_str("x-routing-hook"), Some("yes"));
    let blocked = client.get("/users/7/").header("x-block", "yes").send();
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);
    assert_eq!(blocked.header("location"), None);
    let too_large = client.post("/users/7/").body("abc").send();
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(too_large.header("location"), None);
    assert_eq!(too_large.header_str("x-routing-hook"), Some("yes"));
    assert_eq!(
        *events.lock().unwrap(),
        [
            "before:/users/7/:7",
            "after:308",
            "before:/users/7/:7",
            "after:403",
            "before:/users/7/:none",
            "after:413",
        ]
    );
}

#[test]
fn included_router_root_and_empty_paths_keep_distinct_canonical_routes() {
    let users = APIRouter::with_prefix("/users")
        .get("", |_, _| std::future::ready(named("bare")))
        .get("/", |_, _| std::future::ready(named("slash")));
    let client = TestClient::new(
        App::builder()
            .include_router_with_config(users, IncludeConfig::new().prefix("/v1"))
            .build(),
    );
    assert_eq!(client.get("/v1/users").send().text(), "bare");
    assert_eq!(client.get("/v1/users/").send().text(), "slash");
    assert_eq!(
        client.get("/v1/users//").send().status(),
        StatusCode::NOT_FOUND
    );

    let users =
        APIRouter::with_prefix("/users").get("/", |_, _| std::future::ready(named("slash")));
    let client = TestClient::new(
        App::builder()
            .config(AppConfig::new().trailing_slash_mode(TrailingSlashMode::RedirectWithSlash))
            .include_router(users)
            .build(),
    );
    assert_eq!(
        client.get("/users").send().header_str("location"),
        Some("/users/")
    );

    for config in [IncludeConfig::new(), IncludeConfig::new().prefix("")] {
        let child = APIRouter::new()
            .get("", |_, _| std::future::ready(named("nested-bare")))
            .get("/", |_, _| std::future::ready(named("nested-slash")));
        let nested = APIRouter::with_prefix("/api").include_router_with_config(child, config);
        let client = TestClient::new(App::builder().include_router(nested).build());
        assert_eq!(client.get("/api").send().text(), "nested-bare");
        assert_eq!(client.get("/api/").send().text(), "nested-slash");
    }
    let root = APIRouter::new().get("", |_, _| std::future::ready(named("root")));
    assert_eq!(
        TestClient::new(App::builder().include_router(root).build())
            .get("/")
            .send()
            .text(),
        "root"
    );
}

#[test]
fn slash_forms_publish_distinct_generated_ids_and_exact_reverse_paths() {
    let users = APIRouter::with_prefix("/users")
        .get("", |_, _| std::future::ready(named("bare")))
        .get("/", |_, _| std::future::ready(named("slash")));
    let explicit = fastapi_router::Route::new(Method::Get, "/chosen/").operation_id("chosen_id");
    let app = App::builder()
        .config(AppConfig::new().root_path("/edge"))
        .get("/", |_, _| std::future::ready(named("root")))
        .get("/items", |_, _| std::future::ready(named("bare")))
        .get("/items/", |_, _| std::future::ready(named("slash")))
        .get("/items//", |_, _| std::future::ready(named("double")))
        .route_entry(RouteEntry::from_route(explicit, |_, _| {
            std::future::ready(named("chosen"))
        }))
        .include_router(users)
        .openapi(OpenApiConfig::new())
        .build();
    let spec: serde_json::Value = serde_json::from_str(app.openapi_spec().unwrap()).unwrap();
    let paths = [
        "/", "/items", "/items/", "/items//", "/users", "/users/", "/chosen/",
    ];
    let mut ids = std::collections::HashSet::new();
    for path in paths {
        let id = spec["paths"][path]["get"]["operationId"].as_str().unwrap();
        assert!(ids.insert(id.to_owned()), "duplicate operation ID {id}");
        assert_eq!(app.url_for(id, &[], &[]).unwrap(), format!("/edge{path}"));
    }
    assert_eq!(spec["paths"]["/"]["get"]["operationId"], "get_root");
    assert_eq!(spec["paths"]["/items"]["get"]["operationId"], "get_items");
    assert_eq!(spec["paths"]["/chosen/"]["get"]["operationId"], "chosen_id");
    let client = TestClient::new(app);
    for path in paths {
        assert_eq!(client.get(path).send().status(), StatusCode::OK, "{path}");
    }

    let app = App::builder()
        .config(AppConfig::new().trailing_slash_mode(TrailingSlashMode::Redirect))
        .get("//", |_, _| std::future::ready(named("double-root")))
        .build();
    let id = fastapi_router::Route::new(Method::Get, "//").operation_id;
    assert_eq!(app.url_for(&id, &[], &[]).unwrap(), "/%2F");
    let client = TestClient::new(app);
    let response = client.get("///").send();
    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(response.header_str("location"), Some("/%2F"));
    assert_eq!(client.get("/%2F").send().text(), "double-root");
}

#[test]
fn exact_catch_all_matches_preserve_raw_remainder_in_every_mode() {
    for mode in [
        TrailingSlashMode::Strict,
        TrailingSlashMode::Redirect,
        TrailingSlashMode::RedirectWithSlash,
        TrailingSlashMode::MatchBoth,
    ] {
        let client = TestClient::new(
            App::builder()
                .config(AppConfig::new().trailing_slash_mode(mode))
                .get("/files/{path:path}", |_, req| {
                    let path = req
                        .get_extension::<PathParams>()
                        .unwrap()
                        .get("path")
                        .unwrap();
                    std::future::ready(Response::ok().body_text(path))
                })
                .build(),
        );
        let response = client.get("/files//reports///").send();
        assert_eq!(response.text(), "/reports///");
        assert_eq!(response.header("location"), None);
    }
}

#[test]
fn websocket_predicate_and_admission_share_trailing_slash_resolution() {
    for (mode, canonical, requested, status, selectable) in [
        (
            TrailingSlashMode::Strict,
            "/ws/{id:int}",
            "/ws/7/",
            StatusCode::NOT_FOUND,
            false,
        ),
        (
            TrailingSlashMode::Redirect,
            "/ws/{id:int}",
            "/ws/7/",
            StatusCode::PERMANENT_REDIRECT,
            true,
        ),
        (
            TrailingSlashMode::RedirectWithSlash,
            "/ws/{id:int}/",
            "/ws/7",
            StatusCode::PERMANENT_REDIRECT,
            true,
        ),
        (
            TrailingSlashMode::MatchBoth,
            "/ws/{id:int}/",
            "/ws/7",
            StatusCode::SWITCHING_PROTOCOLS,
            true,
        ),
    ] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let app = App::builder()
            .config(
                AppConfig::new()
                    .root_path("/edge")
                    .trailing_slash_mode(mode),
            )
            .middleware(ObserveRouting(Arc::clone(&events)))
            .websocket(canonical, |_, _, _| std::future::ready(Ok(())))
            .build();
        assert_eq!(app.has_websocket_route(requested), selectable);
        assert!(!app.has_websocket_route("/ws/not-an-int/"));
        let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
        let mut request =
            Request::from_target(Method::Get, format!("{requested}?token=a%2Fb")).unwrap();
        let response =
            futures_executor::block_on(app.handle_websocket_upgrade(&ctx, &mut request, "accept"));
        assert_eq!(response.status(), status);
        assert!(
            response
                .headers()
                .iter()
                .any(|(name, value)| name == "x-routing-hook" && value == b"yes")
        );
        if status == StatusCode::PERMANENT_REDIRECT {
            let target = if mode == TrailingSlashMode::Redirect {
                "/edge/ws/7?token=a%2Fb"
            } else {
                "/edge/ws/7/?token=a%2Fb"
            };
            assert!(
                response
                    .headers()
                    .iter()
                    .any(|(name, value)| name == "location" && value == target.as_bytes())
            );
            assert!(!response.headers().iter().any(|(name, _)| name == "upgrade"));
        }
        assert_eq!(events.lock().unwrap().len(), 2);
    }
}
