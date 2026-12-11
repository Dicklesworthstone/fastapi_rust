use asupersync::runtime::{RuntimeBuilder, reactor::create_reactor};
use fastapi_core::{App, Request, RequestContext, Response, ResponseBody};
use fastapi_http::{ServerConfig, TcpServer};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

mod credential_ambiguity {
    use super::*;
    use fastapi_core::{
        ApiKey, ApiKeyConfig, AppBuilder, BasicAuth, BearerToken, BoxFuture, DigestAuth,
        FromRequest, IntoResponse, Method, OAuth2AuthorizationCodeBearer, OAuth2PasswordBearer,
        OpenIdConnect, RouteEntry,
    };

    fn credential<'a, T: FromRequest + Send + 'static>(
        ctx: &'a RequestContext,
        request: &'a mut Request,
    ) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            if request.path().ends_with("/optional") {
                match Option::<T>::from_request(ctx, request).await {
                    Ok(Some(_)) => Response::ok().body_text("credential-selected"),
                    Ok(None) => Response::ok().body_text("credential-absent"),
                    Err(error) => error.into_response(),
                }
            } else {
                match T::from_request(ctx, request).await {
                    Ok(_) => Response::ok().body_text("credential-selected"),
                    Err(error) => error.into_response(),
                }
            }
        })
    }

    fn routes<T: FromRequest + Send + 'static>(builder: AppBuilder, path: &str) -> AppBuilder {
        builder
            .route_entry(RouteEntry::new_boxed(Method::Get, path, credential::<T>))
            .route_entry(RouteEntry::new_boxed(
                Method::Get,
                format!("{path}/optional"),
                credential::<T>,
            ))
    }

    struct Case {
        target: String,
        fields: Vec<(String, String)>,
        status: u16,
        body: &'static str,
    }

    impl Case {
        fn new(
            target: impl Into<String>,
            fields: &[(&str, &str)],
            status: u16,
            body: &'static str,
        ) -> Self {
            Self {
                target: target.into(),
                fields: fields
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                status,
                body,
            }
        }
    }

    fn connect(addr: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect(addr).expect("credential client connects");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
    }

    fn check_http1_and_http2(app: App, cases: &[Case], erased_handler: bool) {
        let (server, addr, thread) = if erased_handler {
            spawn_server_handler(&(Arc::new(app) as Arc<dyn fastapi_core::Handler>))
        } else {
            spawn_server(app)
        };
        for case in cases {
            let mut client = connect(addr);
            write!(
                client,
                "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n",
                case.target
            )
            .unwrap();
            for (name, value) in &case.fields {
                write!(client, "{name}: {value}\r\n").unwrap();
            }
            client.write_all(b"\r\n").unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").expect("HTTP/1 response");
            assert!(
                headers.starts_with(&format!("HTTP/1.1 {} ", case.status)),
                "handler={erased_handler}, target={}: {response}",
                case.target,
            );
            assert!(body.contains(case.body), "{}: {response}", case.target);
            assert_eq!(
                headers
                    .to_ascii_lowercase()
                    .contains("\r\nwww-authenticate:"),
                case.status == 401,
                "{}: {headers}",
                case.target,
            );
            if case.status != 200 {
                assert!(!body.contains("credential-selected"));
                assert!(!body.contains("credential-absent"));
            }
        }

        let mut client = connect(addr);
        client.write_all(PREFACE).unwrap();
        write_frame(&mut client, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut client);
        write_frame(&mut client, 0x4, 1, 0, &[]);
        let mut decoder = fastapi_http::http2::HpackDecoder::new();
        for (index, case) in cases.iter().enumerate() {
            let id = u32::try_from(index).unwrap() * 2 + 1;
            let mut request = Vec::new();
            for (name, value) in [
                (":method", "GET"),
                (":path", case.target.as_str()),
                (":scheme", "http"),
                (":authority", "localhost"),
            ] {
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut request,
                    name.as_bytes(),
                    value.as_bytes(),
                );
            }
            for (name, value) in &case.fields {
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut request,
                    name.to_ascii_lowercase().as_bytes(),
                    value.as_bytes(),
                );
            }
            write_frame(&mut client, 0x1, 0x5, id, &request);
            let headers = decoder.decode(&read_header_block(&mut client, id)).unwrap();
            assert!(
                headers.contains(&(b":status".to_vec(), case.status.to_string().into_bytes())),
                "handler={erased_handler}, target={}: {headers:?}",
                case.target,
            );
            let bytes = read_data_body(&mut client, id);
            let body = std::str::from_utf8(&bytes).unwrap();
            assert!(body.contains(case.body), "{}: {body}", case.target);
            assert_eq!(
                headers
                    .iter()
                    .any(|(name, _)| name.as_slice() == b"www-authenticate"),
                case.status == 401,
                "{}: {headers:?}",
                case.target,
            );
            if case.status != 200 {
                assert!(!body.contains("credential-selected"));
                assert!(!body.contains("credential-absent"));
            }
        }
        client.shutdown(Shutdown::Both).unwrap();
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("credential server joins");
    }

    #[test]
    fn authorization_ambiguity_and_incomplete_tokens_fail_over_both_protocols() {
        let mut cases = Vec::new();
        for path in [
            "/basic",
            "/bearer",
            "/password",
            "/code",
            "/oidc",
            "/digest",
        ] {
            let optional = format!("{path}/optional");
            for target in [path, optional.as_str()] {
                for fields in [
                    [
                        ("Authorization", "Bearer token"),
                        ("AUTHORIZATION", "Basic dXNlcjpwYXNz"),
                    ],
                    [
                        ("Authorization", "Basic dXNlcjpwYXNz"),
                        ("AUTHORIZATION", "Bearer token"),
                    ],
                    [
                        ("Authorization", "Bearer token"),
                        ("AUTHORIZATION", "Bearer token"),
                    ],
                ] {
                    cases.push(Case::new(
                        target,
                        &fields,
                        400,
                        "Multiple Authorization headers are not allowed",
                    ));
                }
            }
            cases.push(Case::new(optional, &[], 200, "credential-absent"));
        }
        for (path, value) in [
            ("/basic", "Basic dXNlcjpwYXNz"),
            ("/bearer", "bEaReR   aZ09-._~+/=="),
            ("/password", "Bearer token"),
            ("/code", "Bearer token"),
            ("/oidc", "Custom opaque credentials"),
            (
                "/digest",
                "Digest username=\"user\", realm=\"api\", nonce=\"nonce\", uri=\"/digest\", response=\"0123456789abcdef0123456789abcdef\"",
            ),
        ] {
            cases.push(Case::new(
                path,
                &[("Authorization", value)],
                200,
                "credential-selected",
            ));
        }
        for (path, value) in [
            ("/basic/optional", "Bearer token"),
            ("/bearer/optional", "Basic dXNlcjpwYXNz"),
            ("/password/optional", "Basic dXNlcjpwYXNz"),
            ("/code/optional", "Basic dXNlcjpwYXNz"),
            ("/digest/optional", "Bearer token"),
        ] {
            cases.push(Case::new(
                path,
                &[("Authorization", value)],
                200,
                "credential-absent",
            ));
        }
        for (path, value) in [
            ("/basic", "Basic dXNlcjpwYXNz ignored"),
            ("/basic/optional", "Basic dXNlcjpwYXNzA"),
            ("/basic/optional", "Basic On=="),
            ("/bearer", "Bearer token ignored"),
            ("/bearer/optional", "Bearer token, Bearer second"),
            ("/bearer/optional", "Bearer token=inside"),
            ("/password/optional", "Bearer token ignored"),
            ("/code/optional", "Bearer token ignored"),
        ] {
            cases.push(Case::new(
                path,
                &[("Authorization", value)],
                401,
                "Invalid authentication credentials",
            ));
        }
        for erased_handler in [false, true] {
            let builder = routes::<BasicAuth>(App::builder(), "/basic");
            let builder = routes::<BearerToken>(builder, "/bearer");
            let builder = routes::<OAuth2PasswordBearer>(builder, "/password");
            let builder = routes::<OAuth2AuthorizationCodeBearer>(builder, "/code");
            let builder = routes::<OpenIdConnect>(builder, "/oidc");
            let app = routes::<DigestAuth>(builder, "/digest").build();
            check_http1_and_http2(app, &cases, erased_handler);
        }
    }

    #[test]
    fn api_key_source_ambiguity_is_preserved_through_http1_http2_and_mounts() {
        let cases = [
            Case::new(
                "/header/key",
                &[("X-API-Key", "one"), ("x-api-key", "two")],
                400,
                "Multiple API key values",
            ),
            Case::new(
                "/header/key/optional",
                &[("X-API-Key", "same"), ("X-API-Key", "same")],
                400,
                "Multiple API key values",
            ),
            Case::new(
                "/header/key",
                &[
                    ("X-API-Key", "single,opaque"),
                    ("X-Other", "one"),
                    ("X-Other", "two"),
                ],
                200,
                "credential-selected",
            ),
            Case::new("/header/key/optional", &[], 200, "credential-absent"),
            Case::new(
                "/query/key?api_key=one&api_key=two",
                &[],
                400,
                "Multiple API key values",
            ),
            Case::new(
                "/query/key/optional?api_key=same&api%5Fkey=same",
                &[],
                400,
                "Multiple API key values",
            ),
            Case::new(
                "/query/key?api_key=one&other=one&other=two",
                &[],
                200,
                "credential-selected",
            ),
            Case::new(
                "/query/key/optional?other=one&other=two",
                &[],
                200,
                "credential-absent",
            ),
            Case::new(
                "/cookie/key",
                &[("Cookie", "api_key=one; api_key=two")],
                400,
                "Multiple API key values",
            ),
            Case::new(
                "/cookie/key/optional",
                &[("Cookie", "api_key=same"), ("Cookie", "api_key=same")],
                400,
                "Multiple API key values",
            ),
            Case::new(
                "/cookie/key",
                &[
                    ("Cookie", "other=one"),
                    ("Cookie", "api_key=one; other=two"),
                ],
                200,
                "credential-selected",
            ),
            Case::new(
                "/cookie/key/optional",
                &[("Cookie", "other=one"), ("Cookie", "other=two")],
                200,
                "credential-absent",
            ),
        ];
        for erased_handler in [false, true] {
            let mut builder = App::builder();
            for (path, config) in [
                ("/header", ApiKeyConfig::header("X-API-Key")),
                ("/query", ApiKeyConfig::query("api_key")),
                ("/cookie", ApiKeyConfig::cookie("api_key")),
            ] {
                builder = builder.mount(
                    path,
                    routes::<ApiKey>(App::builder().state(config), "/key").build(),
                );
            }
            check_http1_and_http2(builder.build(), &cases, erased_handler);
        }
    }
}

mod digest_request_targets {
    use super::*;
    use fastapi_core::{
        BoxFuture, DigestAuth, FromRequest, IntoResponse, Method, RouteEntry, StatusCode,
    };

    const REALM: &str = "testrealm@host.com";
    const NONCE: &str = "dcd98b7102dd2f0e8b11d0f600bfb0c093";
    const RFC_TARGET: &str = "/dir/index.html";
    const RFC_RESPONSE: &str = "6629fae49393a05397450978507c4ef1";
    const PUBLIC_TARGET: &str = "/api/dir/index%2Ehtml?tag=a&tag=b&next=%2F";
    // Independent hashlib vector using the RFC 2617 credentials and PUBLIC_TARGET.
    const PUBLIC_RESPONSE: &str = "03637d5ecbdffc2da9d65c93a57d92f0";

    fn authorization(uri: &str, response: &str) -> String {
        format!(
            r#"Digest username="Mufasa", realm="{REALM}", nonce="{NONCE}", uri="{uri}", qop=auth, nc=00000001, cnonce="0a4f113b", response="{response}""#
        )
    }

    fn protected<'a>(ctx: &'a RequestContext, request: &'a mut Request) -> BoxFuture<'a, Response> {
        Box::pin(async move {
            let credential = match DigestAuth::from_request(ctx, request).await {
                Ok(credential) => credential,
                Err(error) => return error.into_response(),
            };
            match credential.verify_for_request(request, REALM, NONCE, "Circle Of Life") {
                Ok(true) => Response::ok()
                    .header("x-digest-target", credential.uri.into_bytes())
                    .body_text("digest-verified"),
                Ok(false) => Response::with_status(StatusCode::UNAUTHORIZED),
                Err(error) => error.into_response(),
            }
        })
    }

    #[test]
    fn digest_binds_http1_and_http2_to_original_targets_including_mounts() {
        let cases = [
            (RFC_TARGET, RFC_TARGET, RFC_RESPONSE, "200"),
            (
                "/dir/index.html?admin=true",
                RFC_TARGET,
                RFC_RESPONSE,
                "400",
            ),
            ("/dir/%69ndex.html", RFC_TARGET, RFC_RESPONSE, "400"),
            ("/dir/index.html?", RFC_TARGET, RFC_RESPONSE, "400"),
            (
                "/dir/index.html?",
                "/dir/index.html?",
                "9bf0692745ecf6df9daa3d38bd0d6611",
                "200",
            ),
            (PUBLIC_TARGET, PUBLIC_TARGET, PUBLIC_RESPONSE, "200"),
            (PUBLIC_TARGET, RFC_TARGET, RFC_RESPONSE, "400"),
            (
                "/api/dir/index%2Ehtml?tag=b&tag=a&next=%2F",
                PUBLIC_TARGET,
                PUBLIC_RESPONSE,
                "400",
            ),
        ];
        for erased_handler in [false, true] {
            let child = App::builder()
                .route_entry(RouteEntry::new_boxed(Method::Get, RFC_TARGET, protected))
                .build();
            let app = App::builder()
                .route_entry(RouteEntry::new_boxed(Method::Get, RFC_TARGET, protected))
                .mount("/api", child)
                .build();
            let (server, addr, thread) = if erased_handler {
                spawn_server_handler(&(Arc::new(app) as Arc<dyn fastapi_core::Handler>))
            } else {
                spawn_server(app)
            };

            for (target, uri, digest, status) in cases {
                let mut client = TcpStream::connect(addr).expect("connect HTTP/1");
                client
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                client
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let credentials = authorization(uri, digest);
                write!(
                    client,
                    "GET {target} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {credentials}\r\nX-Original-URL: {RFC_TARGET}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                let mut response = String::new();
                client.read_to_string(&mut response).unwrap();
                let (headers, body) = response.split_once("\r\n\r\n").expect("response headers");
                assert!(
                    headers.starts_with(&format!("HTTP/1.1 {status} ")),
                    "handler={erased_handler}, target={target}: {response}",
                );
                if status == "200" {
                    assert_eq!(body, "digest-verified");
                } else {
                    assert!(body.contains("Digest URI does not match the request target"));
                    assert!(!headers.to_ascii_lowercase().contains("www-authenticate:"));
                }
            }

            let mut client = TcpStream::connect(addr).expect("connect HTTP/2");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client.write_all(PREFACE).unwrap();
            write_frame(&mut client, 0x4, 0, 0, &[]);
            read_settings_handshake(&mut client);
            write_frame(&mut client, 0x4, 1, 0, &[]);
            let mut decoder = fastapi_http::http2::HpackDecoder::new();
            for (index, (target, uri, digest, status)) in cases.into_iter().enumerate() {
                let id = u32::try_from(index).unwrap() * 2 + 1;
                let credentials = authorization(uri, digest);
                let mut request = Vec::new();
                for (name, value) in [
                    (":method", "GET"),
                    (":path", target),
                    (":scheme", "http"),
                    (":authority", "localhost"),
                    ("authorization", credentials.as_str()),
                    ("x-original-url", RFC_TARGET),
                ] {
                    fastapi_http::http2::hpack_encode_literal_without_indexing(
                        &mut request,
                        name.as_bytes(),
                        value.as_bytes(),
                    );
                }
                write_frame(&mut client, 0x1, 0x5, id, &request);
                let headers = decoder.decode(&read_header_block(&mut client, id)).unwrap();
                assert!(
                    headers.contains(&(b":status".to_vec(), status.as_bytes().to_vec())),
                    "handler={erased_handler}, target={target}: {headers:?}",
                );
                let body = read_data_body(&mut client, id);
                if status == "200" {
                    assert_eq!(body.as_slice(), b"digest-verified");
                    assert!(
                        headers.contains(&(b"x-digest-target".to_vec(), uri.as_bytes().to_vec(),))
                    );
                } else {
                    assert!(
                        std::str::from_utf8(&body)
                            .unwrap()
                            .contains("Digest URI does not match the request target")
                    );
                    assert!(
                        headers
                            .iter()
                            .all(|(name, _)| name.as_slice() != b"www-authenticate")
                    );
                }
            }
            client.shutdown(Shutdown::Both).unwrap();
            server.shutdown();
            drop(TcpStream::connect(addr));
            thread.join().expect("Digest target server joins");
        }
    }
}

#[test]
fn http2_peer_reaches_header_admission_and_every_request_stream() {
    use fastapi_core::StatusCode;
    use fastapi_core::middleware::RemoteAddr;

    for mode in 0..3 {
        let config = ServerConfig::new("127.0.0.1:0").with_pre_body_validator(
            fastapi_http::FnValidator::new("actual-peer", |request: &Request| {
                if request.get_extension::<RemoteAddr>()
                    == Some(&RemoteAddr(std::net::Ipv4Addr::LOCALHOST.into()))
                {
                    Ok(())
                } else {
                    Err(Response::with_status(StatusCode::FORBIDDEN))
                }
            }),
        );
        let app = App::builder()
            .post("/peer", |_: &RequestContext, request: &mut Request| {
                let peer = request
                    .get_extension::<RemoteAddr>()
                    .map_or_else(|| "missing".to_owned(), ToString::to_string);
                std::future::ready(
                    Response::ok()
                        .header("x-peer-addr", peer.into_bytes())
                        .body(ResponseBody::Bytes(b"peer-ok".to_vec())),
                )
            })
            .build();
        let (server, addr, thread) = match mode {
            0 => spawn_server_with_config(app, config),
            1 => spawn_server_handler_with_config(
                &(Arc::new(app) as Arc<dyn fastapi_core::Handler>),
                config,
            ),
            _ => spawn_server_closure_with_config(config),
        };
        let mut client = TcpStream::connect(addr).expect("connect H2");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(PREFACE).unwrap();
        write_frame(&mut client, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut client);
        write_frame(&mut client, 0x4, 1, 0, &[]);
        for (id, spoofed) in [(1, "192.0.2.10"), (3, "198.51.100.20")] {
            let mut request = Vec::new();
            for (name, value) in [
                (":method", "POST"),
                (":path", "/peer"),
                (":scheme", "http"),
                (":authority", "localhost"),
                ("content-length", "4"),
                ("expect", "100-continue"),
                ("x-forwarded-for", spoofed),
                ("x-real-ip", spoofed),
            ] {
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut request,
                    name.as_bytes(),
                    value.as_bytes(),
                );
            }
            write_frame(&mut client, 0x1, 0x4, id, &request);
            let headers = fastapi_http::http2::HpackDecoder::new()
                .decode(&read_header_block(&mut client, id))
                .unwrap();
            assert!(
                headers.contains(&(b":status".to_vec(), b"100".to_vec())),
                "mode {mode}: peer metadata must be available before DATA: {headers:?}"
            );
            write_frame(&mut client, 0, 1, id, b"body");
            let headers = fastapi_http::http2::HpackDecoder::new()
                .decode(&read_header_block(&mut client, id))
                .unwrap();
            assert!(headers.contains(&(b":status".to_vec(), b"200".to_vec())));
            assert!(
                headers.contains(&(b"x-peer-addr".to_vec(), b"127.0.0.1".to_vec())),
                "mode {mode}, stream {id}: {headers:?}"
            );
            let expected = if mode == 2 {
                b"closure-path-ok".as_slice()
            } else {
                b"peer-ok".as_slice()
            };
            assert_eq!(read_data_body(&mut client, id), expected);
        }
        client.shutdown(Shutdown::Both).unwrap();
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("peer metadata server join");
    }
}

#[test]
fn tcp_rate_limits_share_the_real_peer_across_http1_http2_and_new_connections() {
    use fastapi_core::middleware::RateLimitMiddleware;
    use std::sync::atomic::{AtomicUsize, Ordering};

    for erased_handler in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        let app = App::builder()
            .middleware(
                RateLimitMiddleware::builder()
                    .requests(1)
                    .per_hour(1)
                    .build(),
            )
            .get("/limited", move |_: &RequestContext, _: &mut Request| {
                handler_calls.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Response::ok().body(ResponseBody::Bytes(b"allowed".to_vec())))
            })
            .build();
        let (server, addr, thread) = if erased_handler {
            spawn_server_handler(&(Arc::new(app) as Arc<dyn fastapi_core::Handler>))
        } else {
            spawn_server(app)
        };
        for (spoofed, status) in [("192.0.2.10", "200"), ("198.51.100.20", "429")] {
            let mut client = TcpStream::connect(addr).expect("connect H1");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write!(client,
                "GET /limited HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {spoofed}\r\nX-Real-IP: {spoofed}\r\nConnection: close\r\n\r\n"
            ).unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")),
                "{response}"
            );
        }

        let mut client = TcpStream::connect(addr).expect("connect H2");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(PREFACE).unwrap();
        write_frame(&mut client, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut client);
        write_frame(&mut client, 0x4, 1, 0, &[]);
        let mut request = Vec::new();
        for (name, value) in [
            (":method", "GET"),
            (":path", "/limited"),
            (":scheme", "http"),
            (":authority", "localhost"),
            ("x-forwarded-for", "203.0.113.30"),
            ("x-real-ip", "203.0.113.30"),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut request,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        write_frame(&mut client, 0x1, 0x5, 1, &request);
        let headers = fastapi_http::http2::HpackDecoder::new()
            .decode(&read_header_block(&mut client, 1))
            .unwrap();
        assert!(
            headers.contains(&(b":status".to_vec(), b"429".to_vec())),
            "changing protocol or forwarding headers must not create a new IP bucket: {headers:?}"
        );
        assert!(!read_data_body(&mut client, 1).is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        client.shutdown(Shutdown::Both).unwrap();
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("rate limit server join");
    }
}

#[test]
fn head_and_bodyless_statuses_end_at_headers_on_http1_and_http2() {
    use fastapi_core::StatusCode;

    let app = App::builder()
        .get("/bytes", |_, _| async {
            Response::ok().body(ResponseBody::Bytes(b"hello".to_vec()))
        })
        .get("/stream", |_, _| async {
            let stream = asupersync::stream::iter(std::iter::once_with(|| -> Vec<u8> {
                panic!("HEAD must never poll a response stream")
            }));
            Response::ok()
                .header("content-length", b"87".to_vec())
                .body(ResponseBody::stream(stream))
        })
        .get("/empty", |_, _| async {
            Response::with_status(StatusCode::NO_CONTENT)
                .header("content-length", b"99".to_vec())
                .body(ResponseBody::Bytes(b"suppressed".to_vec()))
        })
        .get("/cached", |_, _| async {
            Response::with_status(StatusCode::NOT_MODIFIED)
                .header("content-length", b"42".to_vec())
                .header("etag", b"\"v1\"".to_vec())
                .body(ResponseBody::Bytes(b"suppressed".to_vec()))
        })
        .build();
    let (server, addr, thread) = spawn_server(app);
    let cases = [
        ("HEAD", "/bytes", "200", Some("5")),
        ("HEAD", "/stream", "200", Some("87")),
        ("GET", "/empty", "204", None),
        ("HEAD", "/empty", "204", None),
        ("GET", "/cached", "304", Some("42")),
        ("HEAD", "/cached", "304", Some("42")),
    ];

    // Every header terminator must be followed immediately by the next
    // response, including when a selected representation had a nonzero size.
    let mut h1 = TcpStream::connect(addr).expect("connect HTTP/1");
    h1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    for (method, path, _, _) in cases {
        write!(h1, "{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    }
    h1.write_all(b"GET /bytes HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut replies = String::new();
    h1.read_to_string(&mut replies)
        .expect("all pipelined responses");
    let mut sections = replies.split("\r\n\r\n");
    for (_, _, status, length) in cases {
        let header = sections.next().expect("response").to_ascii_lowercase();
        assert!(
            header.starts_with(&format!("http/1.1 {status} ")),
            "{header}"
        );
        let actual = header
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "));
        assert_eq!(actual, length);
        assert!(!header.contains("transfer-encoding:"));
    }
    assert!(sections.next().unwrap().starts_with("HTTP/1.1 200 "));
    assert_eq!(sections.next(), Some("hello"));
    assert_eq!(sections.next(), None);

    let mut h2 = TcpStream::connect(addr).expect("connect HTTP/2");
    h2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    h2.write_all(PREFACE).unwrap();
    write_frame(&mut h2, 0x4, 0, 0, &[]);
    read_settings_handshake(&mut h2);
    write_frame(&mut h2, 0x4, 1, 0, &[]);
    for (id, (method, path, status, length)) in (1..).step_by(2).zip(cases) {
        let mut request = Vec::new();
        for (name, value) in [
            (":method", method),
            (":path", path),
            (":scheme", "http"),
            (":authority", "localhost"),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut request,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        write_frame(&mut h2, 0x1, 0x5, id, &request);
        let (ty, flags, sid, payload) = read_frame(&mut h2);
        assert_eq!(
            (ty, flags & 0x5, sid),
            (0x1, 0x5, id),
            "HEADERS must end stream"
        );
        let headers = fastapi_http::http2::HpackDecoder::new()
            .decode(&payload)
            .unwrap();
        assert!(headers.contains(&(b":status".to_vec(), status.as_bytes().to_vec())));
        let actual = headers
            .iter()
            .find(|(n, _)| n == b"content-length")
            .map(|(_, v)| v.as_slice());
        assert_eq!(actual, length.map(str::as_bytes));
    }
    h2.shutdown(Shutdown::Both).unwrap();
    server.shutdown();
    drop(TcpStream::connect(addr));
    thread.join().expect("join bodyless response server");
}

#[test]
fn http2_response_lengths_match_buffered_empty_and_streamed_representations() {
    let app = App::builder()
        .get("/buffered", |_, _| async {
            Response::ok()
                .header("content-length", b"99".to_vec())
                .header("Content-Length", b"invalid".to_vec())
                .body(ResponseBody::Bytes(b"body".to_vec()))
        })
        .get("/empty", |_, _| async {
            Response::ok().header("content-length", b"99".to_vec())
        })
        .get("/stream", |_, _| async {
            Response::ok()
                .header("content-length", b"04, 4".to_vec())
                .header("Content-Length", b"004".to_vec())
                .body(ResponseBody::stream(asupersync::stream::iter(vec![
                    Vec::new(),
                    b"bo".to_vec(),
                    Vec::new(),
                    b"dy".to_vec(),
                    Vec::new(),
                ])))
        })
        .build();
    let (server, addr, thread) = spawn_server(app);
    let mut client = TcpStream::connect(addr).expect("connect HTTP/2");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client.write_all(PREFACE).unwrap();
    write_frame(&mut client, 0x4, 0, 0, &[]);
    read_settings_handshake(&mut client);
    write_frame(&mut client, 0x4, 1, 0, &[]);

    for (id, path, expected) in [
        (1, "/buffered", b"body".as_slice()),
        (3, "/empty", b"".as_slice()),
        (5, "/stream", b"body".as_slice()),
    ] {
        let mut request = Vec::new();
        for (name, value) in [
            (":method", "GET"),
            (":path", path),
            (":scheme", "http"),
            (":authority", "localhost"),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut request,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        write_frame(&mut client, 0x1, 0x5, id, &request);
        let (kind, flags, stream_id, head) = read_frame(&mut client);
        assert_eq!((kind, flags & 0x4, stream_id), (0x1, 0x4, id));
        let headers = fastapi_http::http2::HpackDecoder::new()
            .decode(&head)
            .unwrap();
        let lengths: Vec<_> = headers
            .iter()
            .filter(|(name, _)| name == b"content-length")
            .map(|(_, value)| value.as_slice())
            .collect();
        let length = expected.len().to_string();
        assert_eq!(lengths, vec![length.as_bytes()]);
        if expected.is_empty() {
            assert_ne!(flags & 0x1, 0, "empty response ends with HEADERS");
        } else {
            assert_eq!(flags & 0x1, 0, "body must follow HEADERS");
            assert_eq!(read_data_body(&mut client, id), expected);
        }
    }

    client.shutdown(Shutdown::Both).unwrap();
    server.shutdown();
    drop(TcpStream::connect(addr));
    thread.join().expect("join response length server");
}

#[test]
fn all_dispatch_modes_enforce_handler_deadlines_on_http1_and_http2() {
    // The transport and application limits are independent ceilings. Exercise
    // both orderings through concrete App and erased Handler entry points;
    // closure handlers retain the server's timeout.
    for (mode, app_timeout_ms, server_timeout_ms) in [
        (0, 30_000, 300),
        (1, 30_000, 300),
        (2, 30_000, 300),
        (0, 300, 30_000),
        (1, 300, 30_000),
    ] {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (server, addr, server_thread) =
            spawn_deadline_server(mode, Arc::clone(&events), app_timeout_ms, server_timeout_ms);
        let mut stream = TcpStream::connect(addr).expect("connect H2");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("read timeout");
        stream.write_all(PREFACE).expect("preface");
        write_frame(&mut stream, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut stream);
        write_frame(&mut stream, 0x4, 1, 0, &[]);

        // A timed-out H2 stream must release its future and dependencies while
        // preserving the connection for a fresh, independently budgeted request.
        for (stream_id, path, status, expected_body) in [
            (1, "/stuck", "504", "Gateway Timeout"),
            (3, "/fast", "200", "deadline-ok"),
        ] {
            let mut headers = Vec::new();
            for (name, value) in [
                (":method", "GET"),
                (":scheme", "http"),
                (":path", path),
                (":authority", "localhost"),
            ] {
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut headers,
                    name.as_bytes(),
                    value.as_bytes(),
                );
            }
            let started = Instant::now();
            write_frame(&mut stream, 0x1, 0x5, stream_id, &headers);
            let response_headers = read_header_block(&mut stream, stream_id);
            let decoded = fastapi_http::http2::HpackDecoder::new()
                .decode(&response_headers)
                .expect("response headers");
            assert!(
                decoded.contains(&(b":status".to_vec(), status.as_bytes().to_vec())),
                "mode {mode}, {path}: {decoded:?}"
            );
            let body = read_data_body(&mut stream, stream_id);
            assert!(String::from_utf8_lossy(&body).starts_with(expected_body));
            if stream_id == 1 {
                assert!(
                    started.elapsed() >= Duration::from_millis(150),
                    "timeout must wait for the configured deadline"
                );
            }
        }
        assert_eq!(
            *events.lock().expect("events"),
            ["deadline", "dropped", "cleanup"],
            "H2 mode {mode} must drop the handler before resource cleanup"
        );
        stream.shutdown(Shutdown::Both).expect("close H2");

        // HTTP/1.1 retains its close-on-timeout policy, including when using
        // the Handler trait-object entry point instead of a concrete App.
        for (path, status, expected_body, connection) in [
            ("/stuck", "504", "Gateway Timeout", "keep-alive"),
            ("/fast", "200", "deadline-ok", "close"),
        ] {
            let mut stream = TcpStream::connect(addr).expect("connect H1");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .expect("read timeout");
            write!(
                stream,
                "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: {connection}\r\n\r\n"
            )
            .expect("request");
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .expect("complete response");
            assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
            assert!(response.to_ascii_lowercase().contains("connection: close"));
            let (_, body) = response.split_once("\r\n\r\n").expect("headers");
            assert!(body.starts_with(expected_body));
        }

        server.shutdown();
        drop(TcpStream::connect(addr));
        server_thread.join().expect("deadline server join");
        assert_eq!(
            *events.lock().expect("events"),
            [
                "deadline", "dropped", "cleanup", "deadline", "dropped", "cleanup"
            ],
            "H1 mode {mode} must finalize its timed-out handler too"
        );
    }
}

#[test]
fn http2_pending_handler_processes_peer_reset_before_its_deadline() {
    fn request(path: &str) -> Vec<u8> {
        let mut headers = vec![0x82, 0x86];
        for (name, value) in [(":path", path), (":authority", "localhost")] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut headers,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        headers
    }

    for mode in 0..3 {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (server, addr, thread) =
            spawn_deadline_server(mode, Arc::clone(&events), 30_000, 30_000);
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        h2_handshake_with_window(&mut stream, 65_535);
        let mut stuck = request("/stuck");
        fastapi_http::http2::hpack_encode_literal_without_indexing(
            &mut stuck,
            b"x-cancel-test",
            b"yes",
        );
        write_frame(&mut stream, 1, 5, 1, &stuck);
        write_frame(&mut stream, 6, 0, 0, b"waiting!");
        assert_eq!(read_frame(&mut stream), (6, 1, 0, b"waiting!".to_vec()));
        assert_eq!(*events.lock().unwrap(), ["deadline"]);

        let mut other = request("/fast");
        other.extend_from_slice(b"\x40\x07x-proof\x03");
        write_frame(&mut stream, 1, 1, 3, &other);
        write_frame(&mut stream, 9, 4, 3, b"yes");
        assert_eq!(
            read_frame(&mut stream),
            (3, 0, 3, rst_stream_payload(7).to_vec())
        );
        write_frame(&mut stream, 3, 0, 1, &rst_stream_payload(8));
        write_frame(&mut stream, 6, 0, 0, b"cleaned!");
        assert_eq!(read_frame(&mut stream), (6, 1, 0, b"cleaned!".to_vec()));
        assert_eq!(*events.lock().unwrap(), ["deadline", "dropped", "cleanup"]);

        let mut fast = request("/fast");
        fast.push(0xbe);
        write_frame(&mut stream, 1, 5, 5, &fast);
        let _ = read_header_block(&mut stream, 5);
        assert_eq!(read_data_body(&mut stream, 5), b"deadline-ok");
        stream.shutdown(Shutdown::Both).unwrap();
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().unwrap();
        assert_eq!(*events.lock().unwrap(), ["deadline", "dropped", "cleanup"]);
    }
}

struct HandlerDropProbe(Arc<std::sync::Mutex<Vec<&'static str>>>);

impl Drop for HandlerDropProbe {
    fn drop(&mut self) {
        self.0.lock().expect("events").push("dropped");
    }
}

fn deadline_test_response(
    ctx: &RequestContext,
    req: &mut Request,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> {
    let deadline_visible = ctx.deadline().is_some() && !ctx.deadline_exceeded();
    if req.path() == "/stuck" {
        if req.headers().get("x-cancel-test").is_some() {
            let tasks = fastapi_core::BackgroundTasks::new();
            let skipped = Arc::clone(&events);
            tasks.add(move || skipped.lock().unwrap().push("background"));
            req.insert_extension(tasks);
        }
        events.lock().expect("events").push(if deadline_visible {
            "deadline"
        } else {
            "missing deadline"
        });
        let cleanup_events = Arc::clone(&events);
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                cleanup_events.lock().expect("events").push("cleanup");
            })
        }));
        let guard = HandlerDropProbe(events);
        Box::pin(async move {
            let _guard = guard;
            std::future::pending::<Response>().await
        })
    } else {
        let body = if deadline_visible && !ctx.cx().is_cancel_requested() {
            "deadline-ok"
        } else {
            "deadline missing or connection cancelled"
        };
        Box::pin(std::future::ready(
            Response::ok().body(ResponseBody::Bytes(body.as_bytes().to_vec())),
        ))
    }
}

fn spawn_deadline_server(
    mode: u8,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    app_timeout_ms: u64,
    server_timeout_ms: u64,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    let config = ServerConfig::new("127.0.0.1:0")
        .with_request_timeout(asupersync::Time::from_millis(server_timeout_ms));
    let server = Arc::new(TcpServer::new(config));
    let thread_server = Arc::clone(&server);
    let (addr_tx, addr_rx) = mpsc::channel();
    let server_thread = std::thread::spawn(move || {
        let runtime = http2_test_runtime();
        runtime.block_on(async move {
            let cx = runtime_cx();
            let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            addr_tx
                .send(listener.local_addr().expect("address"))
                .expect("send address");
            if mode == 2 {
                let _ = thread_server
                    .serve_on(&cx, listener, move |ctx, req| {
                        deadline_test_response(&ctx, req, Arc::clone(&events))
                    })
                    .await;
            } else {
                let slow_events = Arc::clone(&events);
                let app = Arc::new(
                    App::builder()
                        .config(fastapi_core::AppConfig::new().request_timeout_ms(app_timeout_ms))
                        .get("/stuck", move |ctx: &RequestContext, req: &mut Request| {
                            deadline_test_response(ctx, req, Arc::clone(&slow_events))
                        })
                        .get("/fast", move |ctx: &RequestContext, req: &mut Request| {
                            deadline_test_response(ctx, req, Arc::clone(&events))
                        })
                        .build(),
                );
                if mode == 0 {
                    let _ = thread_server.serve_on_app(&cx, listener, app).await;
                } else {
                    // Keep App policy through both Arc and a middleware layer.
                    let layered = fastapi_core::middleware::Layer::new(
                        fastapi_core::middleware::NoopMiddleware,
                    )
                    .wrap(app);
                    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(layered);
                    let _ = thread_server.serve_on_handler(&cx, listener, handler).await;
                }
            }
        });
    });
    (
        server,
        addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("address"),
        server_thread,
    )
}

#[test]
fn http2_handler_uses_the_apps_request_body_limit() {
    let app = App::builder()
        .config(fastapi_core::AppConfig::new().max_body_size(4096))
        .get("/", |ctx: &RequestContext, _: &mut Request| {
            std::future::ready(Response::ok().body(ResponseBody::Bytes(
                ctx.max_body_size().to_string().into_bytes(),
            )))
        })
        .build();
    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, thread) = spawn_server_handler(&handler);
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(PREFACE).unwrap();
    write_frame(&mut stream, 0x4, 0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 1, 0, &[]);
    // HPACK indexed GET, http, and /, followed by a literal :authority.
    let mut headers = vec![0x82, 0x86, 0x84];
    fastapi_http::http2::hpack_encode_literal_without_indexing(
        &mut headers,
        b":authority",
        b"localhost",
    );
    write_frame(&mut stream, 0x1, 0x5, 1, &headers);
    let _headers = read_header_block(&mut stream, 1);
    let body = read_data_body(&mut stream, 1);
    stream.shutdown(Shutdown::Both).unwrap();
    server.shutdown();
    drop(TcpStream::connect(addr));
    thread.join().unwrap();
    assert_eq!(body, b"4096");
}

#[test]
fn http2_dispatch_modes_finalize_stream_and_background_resources() {
    for mode in 0..3 {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (server, addr, server_thread) = spawn_cleanup_server(mode, &events, None);
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream.write_all(PREFACE).expect("preface");
        write_frame(&mut stream, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut stream);
        write_frame(&mut stream, 0x4, 1, 0, &[]);
        let headers = [
            0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab,
            0x90, 0xf4, 0xff,
        ];
        for stream_id in [1, 3] {
            write_frame(&mut stream, 0x1, 0x5, stream_id, &headers);
            let response_headers = read_header_block(&mut stream, stream_id);
            let decoded = fastapi_http::http2::HpackDecoder::new()
                .decode(&response_headers)
                .expect("headers");
            assert!(decoded.contains(&(b":status".to_vec(), b"200".to_vec())));
            assert_eq!(read_data_body(&mut stream, stream_id), b"live h2 resource");
        }
        // Joining the actual server guarantees completion, rather than racing DATA delivery.
        stream.shutdown(Shutdown::Both).expect("close client");
        server.shutdown();
        drop(TcpStream::connect(addr));
        server_thread.join().expect("cleanup server join");
        assert_eq!(
            *events.lock().expect("events"),
            [
                "body",
                "background",
                "cleanup",
                "body",
                "background",
                "cleanup"
            ]
        );
    }
}

#[test]
fn peer_goaway_during_flow_control_finishes_or_abandons_the_response_by_code() {
    for mode in 0..3 {
        for graceful in [true, false] {
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (server, addr, thread) = spawn_cleanup_server(mode, &events, None);
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            h2_handshake_with_window(&mut stream, 1);
            let get = [0x82, 0x86, 0x84, 0x01, 1, b'x'];
            write_frame(&mut stream, 1, 5, 1, &get);
            read_header_block(&mut stream, 1);
            assert_eq!(read_frame(&mut stream), (0, 0, 1, b"l".to_vec()));

            let mut goaway = [0; 8];
            if !graceful {
                goaway[7] = 2; // INTERNAL_ERROR, the peer is abandoning the connection
            }
            write_frame(&mut stream, 7, 0, 0, &goaway);
            if graceful {
                assert_eq!(
                    read_frame(&mut stream),
                    (7, 0, 0, vec![0, 0, 0, 1, 0, 0, 0, 0])
                );
                write_frame(&mut stream, 6, 0, 0, b"draining");
                assert_eq!(read_frame(&mut stream), (6, 1, 0, b"draining".to_vec()));
                write_frame(&mut stream, 8, 0, 1, &window_update_payload(64));
                assert_eq!(read_data_body(&mut stream, 1), b"ive h2 resource");
            }
            assert_connection_closed(&mut stream);
            server.shutdown();
            drop(TcpStream::connect(addr));
            thread.join().unwrap();
            let events = events.lock().unwrap();
            if graceful {
                assert_eq!(*events, ["body", "background", "cleanup"]);
            } else {
                assert_eq!(*events, ["body", "cleanup"]);
            }
        }
    }
}

#[test]
fn http2_peer_reset_during_response_discards_background_and_reuses_connection() {
    for mode in 0..3 {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (server, addr, thread) = spawn_cleanup_server(mode, &events, None);
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream.write_all(PREFACE).expect("preface");
        // One byte of response credit makes the writer stop inside its first chunk.
        write_frame(&mut stream, 0x4, 0, 0, &[0, 4, 0, 0, 0, 1]);
        read_settings_handshake(&mut stream);
        write_frame(&mut stream, 0x4, 1, 0, &[]);
        let request = [0x82, 0x86, 0x84, 0x01, 1, b'x'];
        write_frame(&mut stream, 0x1, 0x5, 1, &request);
        let (ty, flags, id, _) = read_frame(&mut stream);
        assert_eq!((ty, flags, id), (0x1, 0x4, 1));
        let (ty, flags, id, first_byte) = read_frame(&mut stream);
        assert_eq!((ty, flags, id), (0x0, 0, 1));
        assert_eq!(first_byte, b"l");

        // A peer can abandon a refused upload without sending a final frame.
        // Keep stream 1 alive across more such refusals than the recent-ID cache.
        const NEXT_STREAM_ID: u32 = 133;
        for id in (3..NEXT_STREAM_ID).step_by(2) {
            write_frame(&mut stream, 0x1, 0x4, id, &request);
        }
        for expected in (3..NEXT_STREAM_ID).step_by(2) {
            let (ty, flags, id, code) = read_frame(&mut stream);
            assert_eq!((ty, flags, id), (0x3, 0, expected));
            assert_eq!(code, rst_stream_payload(0x7));
        }
        assert_eq!(*events.lock().expect("events"), ["body"]);

        write_frame(&mut stream, 0x3, 0, 1, &rst_stream_payload(0x8));
        // This ACK must follow cleanup and precede any frames for the next request.
        write_frame(&mut stream, 0x4, 0, 0, &[0, 4, 0, 0, 0xff, 0xff]);
        let (ty, flags, id, ack) = read_frame(&mut stream);
        assert_eq!((ty, flags, id), (0x4, 1, 0));
        assert!(ack.is_empty());
        assert_eq!(*events.lock().expect("events"), ["body", "cleanup"]);

        write_frame(&mut stream, 0x1, 0x5, NEXT_STREAM_ID, &request);
        let headers = read_header_block(&mut stream, NEXT_STREAM_ID);
        let decoded = fastapi_http::http2::HpackDecoder::new()
            .decode(&headers)
            .expect("response headers");
        assert!(decoded.contains(&(b":status".to_vec(), b"200".to_vec())));
        assert_eq!(
            read_data_body(&mut stream, NEXT_STREAM_ID),
            b"live h2 resource"
        );
        stream.shutdown(Shutdown::Both).expect("close client");
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("join server");
        assert_eq!(
            *events.lock().expect("events"),
            ["body", "cleanup", "body", "background", "cleanup"]
        );
    }
}

#[derive(Default)]
struct BodyGate {
    state: std::sync::Mutex<GateState>,
    polled: std::sync::Condvar,
}

#[derive(Default)]
struct GateState {
    next: Option<Vec<u8>>,
    finish: bool,
    waker: Option<std::task::Waker>,
    polls: usize,
}

impl BodyGate {
    fn advance(&self, next: Option<&[u8]>) {
        let mut state = self.state.lock().unwrap();
        state.next = next.map(<[u8]>::to_vec);
        state.finish = next.is_none();
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }
}

struct GatedBody {
    gate: Arc<BodyGate>,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl asupersync::stream::Stream for GatedBody {
    type Item = Vec<u8>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Vec<u8>>> {
        let mut state = self.gate.state.lock().unwrap();
        state.polls += 1;
        self.gate.polled.notify_all();
        if let Some(chunk) = state.next.take() {
            return std::task::Poll::Ready(Some(chunk));
        }
        if state.finish {
            return std::task::Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        std::task::Poll::Pending
    }
}

impl Drop for GatedBody {
    fn drop(&mut self) {
        self.events.lock().unwrap().push("gated drop");
    }
}

#[test]
fn pending_response_services_peer_and_preserves_partial_reads_across_body_progress() {
    for mode in 0..3 {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let gate = Arc::new(BodyGate::default());
        let (server, addr, thread) = spawn_cleanup_server(mode, &events, Some(Arc::clone(&gate)));
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        h2_handshake_with_window(&mut stream, 65_535);
        let request = [0x82, 0x86, 0x84, 0x01, 1, b'x'];
        let mut gated = request.to_vec();
        fastapi_http::http2::hpack_encode_literal_without_indexing(
            &mut gated,
            b"x-gated-body",
            b"yes",
        );

        write_frame(&mut stream, 0x1, 0x5, 1, &gated);
        let _ = read_header_block(&mut stream, 1);
        write_frame(&mut stream, 0x6, 0, 0, b"idlebody");
        assert_eq!(read_frame(&mut stream), (0x6, 1, 0, b"idlebody".to_vec()));
        write_frame(&mut stream, 0x3, 0, 1, &rst_stream_payload(0x8));

        write_frame(&mut stream, 0x1, 0x5, 3, &gated);
        let _ = read_header_block(&mut stream, 3);
        assert_eq!(*events.lock().unwrap(), ["gated drop", "cleanup"]);

        // Leave three bytes of a PING payload outstanding, then wake the producer.
        stream.write_all(&[0, 0, 8, 6, 0, 0, 0, 0, 0]).unwrap();
        stream.write_all(b"split").unwrap();
        gate.advance(Some(b"first"));
        assert_eq!(read_frame(&mut stream), (0, 0, 3, b"first".to_vec()));
        stream.write_all(b"123").unwrap();
        assert_eq!(read_frame(&mut stream), (6, 1, 0, b"split123".to_vec()));

        // Start a refused request and split the next wire frame inside its header.
        // Two pending polls cover the first HEADERS and the continuation wait.
        let polls = gate.state.lock().unwrap().polls;
        let mut other = request.to_vec();
        other.extend_from_slice(b"\x40\x07x-proof\x03");
        write_frame(&mut stream, 1, 1, 5, &other);
        stream.write_all(&[0, 0, 3, 9, 4]).unwrap();
        let (state, _) = gate
            .polled
            .wait_timeout_while(
                gate.state.lock().unwrap(),
                Duration::from_secs(5),
                |state| state.polls < polls + 2,
            )
            .unwrap();
        assert!(
            state.polls >= polls + 2,
            "producer was starved by partial CONTINUATION"
        );
        drop(state);
        gate.advance(Some(b"second"));
        assert_eq!(read_frame(&mut stream), (0, 0, 3, b"second".to_vec()));
        gate.advance(None);
        assert_eq!(read_frame(&mut stream), (0, 1, 3, Vec::new()));

        // The old stream owner and the header bytes must survive response completion.
        stream.write_all(&[0, 0, 0, 5]).unwrap();
        stream.write_all(b"yes").unwrap();
        assert_eq!(
            read_frame(&mut stream),
            (3, 0, 5, rst_stream_payload(7).to_vec())
        );
        let mut next = request.to_vec();
        next.push(0xbe); // dynamic index inserted on the refused stream
        write_frame(&mut stream, 1, 5, 7, &next);
        let _ = read_header_block(&mut stream, 7);
        assert_eq!(read_data_body(&mut stream, 7), b"live h2 resource");
        stream.shutdown(Shutdown::Both).unwrap();
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            [
                "gated drop",
                "cleanup",
                "gated drop",
                "background",
                "cleanup",
                "body",
                "background",
                "cleanup",
            ]
        );
    }
}

fn spawn_cleanup_server(
    mode: u8,
    events: &Arc<std::sync::Mutex<Vec<&'static str>>>,
    gate: Option<Arc<BodyGate>>,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    let handler_events = Arc::clone(events);
    let app_gate = gate.clone();
    let app = App::builder()
        .get("/", move |ctx: &RequestContext, req: &mut Request| {
            std::future::ready(cleanup_response(
                ctx,
                req,
                Arc::clone(&handler_events),
                app_gate.as_ref(),
            ))
        })
        .build();
    match mode {
        0 => spawn_server_with_config(
            app,
            ServerConfig::new("127.0.0.1:0").with_http2_max_concurrent_streams(1),
        ),
        1 => spawn_server_handler_with_config(
            &(Arc::new(app) as Arc<dyn fastapi_core::Handler>),
            ServerConfig::new("127.0.0.1:0").with_http2_max_concurrent_streams(1),
        ),
        _ => spawn_cleanup_closure(Arc::clone(events), gate),
    }
}

#[test]
fn pending_h2_response_handles_peer_controls_and_releases_request_on_reset() {
    for mode in 0..3 {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (server, addr, thread) = spawn_cleanup_server(mode, &events, None);
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        h2_handshake_with_window(&mut client, 65_535);

        let request = [0x82, 0x86, 0x84, 0x01, 1, b'x'];
        let mut pending = request.to_vec();
        fastapi_http::http2::hpack_encode_literal_without_indexing(
            &mut pending,
            b"x-pending",
            b"yes",
        );
        write_frame(&mut client, 0x1, 0x5, 1, &pending);
        read_header_block(&mut client, 1);

        write_frame(&mut client, 0x6, 0, 0, b"pending!");
        assert_eq!(read_frame(&mut client), (0x6, 1, 0, b"pending!".to_vec()));
        write_frame(&mut client, 0x1, 0x5, 3, &request);
        assert_eq!(
            read_frame(&mut client),
            (0x3, 0, 3, rst_stream_payload(0x7).to_vec())
        );
        write_frame(&mut client, 0x3, 0, 1, &rst_stream_payload(0x8));
        write_frame(&mut client, 0x1, 0x5, 5, &request);
        read_header_block(&mut client, 5);
        assert_eq!(read_data_body(&mut client, 5), b"live h2 resource");

        client.shutdown(Shutdown::Both).unwrap();
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("server join");
        assert_eq!(
            *events.lock().unwrap(),
            ["drop pending", "cleanup", "body", "background", "cleanup"]
        );
    }
}

struct PendingBody(Arc<std::sync::Mutex<Vec<&'static str>>>);

impl asupersync::stream::Stream for PendingBody {
    type Item = Vec<u8>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Pending
    }
}

impl Drop for PendingBody {
    fn drop(&mut self) {
        self.0.lock().unwrap().push("drop pending");
    }
}

fn cleanup_response(
    ctx: &RequestContext,
    req: &mut Request,
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    gate: Option<&Arc<BodyGate>>,
) -> Response {
    use std::sync::atomic::{AtomicBool, Ordering};
    let released = Arc::new(AtomicBool::new(false));
    let cleanup_released = Arc::clone(&released);
    let cleanup_events = Arc::clone(&events);
    ctx.cleanup_stack().push(Box::new(move || {
        Box::pin(async move {
            cleanup_released.store(true, Ordering::SeqCst);
            cleanup_events.lock().expect("events").push("cleanup");
        })
    }));
    let background_events = Arc::clone(&events);
    let background_released = Arc::clone(&released);
    let tasks = fastapi_core::BackgroundTasks::new();
    tasks.add(move || {
        assert!(!background_released.load(Ordering::SeqCst));
        background_events.lock().expect("events").push("background");
    });
    req.insert_extension(tasks);
    if req.headers().get("x-pending").is_some() {
        return Response::ok().body(ResponseBody::stream(PendingBody(events)));
    }
    if req.headers().get("x-gated-body").is_some() {
        let stream = GatedBody {
            gate: Arc::clone(gate.expect("configured gate")),
            events,
        };
        return Response::ok().body(ResponseBody::stream(stream));
    }
    let body = asupersync::stream::iter(std::iter::once_with(move || {
        assert!(!released.load(Ordering::SeqCst));
        events.lock().expect("events").push("body");
        b"live h2 resource".to_vec()
    }));
    Response::ok().body(ResponseBody::stream(body))
}

fn spawn_cleanup_closure(
    events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    gate: Option<Arc<BodyGate>>,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    let server = Arc::new(TcpServer::new(
        ServerConfig::new("127.0.0.1:0").with_http2_max_concurrent_streams(1),
    ));
    let thread_server = Arc::clone(&server);
    let (addr_tx, addr_rx) = mpsc::channel();
    let server_thread = std::thread::spawn(move || {
        let runtime = http2_test_runtime();
        runtime.block_on(async move {
            let cx = runtime_cx();
            let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            addr_tx
                .send(listener.local_addr().expect("address"))
                .expect("send address");
            let result = thread_server
                .serve_on(&cx, listener, move |ctx, req| {
                    std::future::ready(cleanup_response(
                        &ctx,
                        req,
                        Arc::clone(&events),
                        gate.as_ref(),
                    ))
                })
                .await;
            assert!(
                matches!(result, Err(fastapi_http::ServerError::Shutdown)),
                "explicit server drain must return Shutdown: {result:?}"
            );
        });
    });
    (
        server,
        addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("address"),
        server_thread,
    )
}

#[test]
fn encoded_and_aliased_static_paths_cannot_bypass_explicit_route_denials() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let directory = std::env::temp_dir().join(format!(
        "fastapi-static-route-denial-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).expect("static fixture directory");
    std::fs::write(directory.join("private.txt"), b"private file contents")
        .expect("private fixture");
    let cases = [
        ("/assets/private%2Etxt?tag=a&tag=b&next=%2F", true),
        ("/ass%65ts/private.txt?tag=a&tag=b&next=%2F", true),
        ("/assets%2Fprivate.txt?tag=a&tag=b&next=%2F", true),
        ("/assets/%2E/private.txt", false),
        ("/assets/./private.txt", false),
        ("/assets//private.txt", false),
    ];

    for handler_mode in [false, true] {
        let app = App::builder()
            .get(
                "/assets/private.txt",
                |_: &RequestContext, request: &mut Request| {
                    let body = format!(
                        "denied|{}|{}|{}",
                        request.path(),
                        request.query().unwrap_or("<no query>"),
                        request.raw_target().unwrap_or("<no target>"),
                    );
                    std::future::ready(
                        Response::with_status(fastapi_core::StatusCode::FORBIDDEN).body_text(body),
                    )
                },
            )
            .static_files(fastapi_core::StaticFiles::new(&directory).prefix("/assets"))
            .build();
        let (server, addr, thread) = if handler_mode {
            spawn_server_handler(&(Arc::new(app) as Arc<dyn fastapi_core::Handler>))
        } else {
            spawn_server(app)
        };
        let mut observed = Vec::new();
        for (target, explicit_override) in cases {
            let mut client = TcpStream::connect(addr).expect("connect HTTP/1");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            write!(
                client,
                "GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
            .expect("HTTP/1 request");
            let mut wire = String::new();
            client.read_to_string(&mut wire).expect("HTTP/1 response");
            let (head, body) = wire.split_once("\r\n\r\n").expect("HTTP/1 headers");
            let status = head.split_whitespace().nth(1).expect("status").to_owned();
            observed.push(("HTTP/1", target, explicit_override, status, body.to_owned()));
        }

        let mut client = TcpStream::connect(addr).expect("connect HTTP/2");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client.write_all(PREFACE).expect("preface");
        write_frame(&mut client, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut client);
        write_frame(&mut client, 0x4, 1, 0, &[]);
        for (stream_id, (target, explicit_override)) in (1..).step_by(2).zip(cases) {
            let mut request = Vec::new();
            for (name, value) in [
                (":method", "GET"),
                (":path", target),
                (":scheme", "http"),
                (":authority", "localhost"),
            ] {
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut request,
                    name.as_bytes(),
                    value.as_bytes(),
                );
            }
            write_frame(&mut client, 0x1, 0x5, stream_id, &request);
            let (kind, flags, response_stream, block) = read_frame(&mut client);
            assert_eq!((kind, flags & 0x4, response_stream), (0x1, 0x4, stream_id));
            let headers = fastapi_http::http2::HpackDecoder::new()
                .decode(&block)
                .expect("response headers");
            let status = headers
                .iter()
                .find(|(name, _)| name == b":status")
                .map(|(_, value)| String::from_utf8(value.clone()).expect("status"))
                .expect("status header");
            let body = if flags & 0x1 == 0 {
                read_data_body(&mut client, stream_id)
            } else {
                Vec::new()
            };
            observed.push((
                "HTTP/2",
                target,
                explicit_override,
                status,
                String::from_utf8(body).expect("text response"),
            ));
        }
        client
            .shutdown(Shutdown::Both)
            .expect("close HTTP/2 client");
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("static route denial server join");

        for (protocol, target, explicit_override, status, body) in observed {
            assert_eq!(status, "403", "{protocol}: {target}");
            assert!(
                !body.contains("private file contents"),
                "{protocol}: {target}"
            );
            if explicit_override {
                assert_eq!(
                    body,
                    format!("denied|/assets/private.txt|tag=a&tag=b&next=%2F|{target}"),
                    "{protocol} must decode routing once while retaining the query and raw target"
                );
            }
        }
    }
}

mod stream_failures {
    use super::*;
    use asupersync::stream::Stream;
    use fastapi_core::StreamError;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    #[derive(Clone, Copy)]
    enum Failure {
        Io,
        Cancelled,
        Short,
        Long,
        ConflictingLength,
    }

    struct FailingBody {
        step: usize,
        failure: Failure,
        events: Arc<Mutex<Vec<&'static str>>>,
        released: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl Stream for FailingBody {
        type Item = Result<Vec<u8>, StreamError>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            assert!(!self.released.load(Ordering::SeqCst));
            self.step += 1;
            match self.step {
                1 => {
                    self.events.lock().expect("events").push("body");
                    Poll::Ready(Some(Ok(b"prefix".to_vec())))
                }
                2 => {
                    match self.failure {
                        Failure::Short => {
                            self.events.lock().expect("events").push("end");
                            return Poll::Ready(None);
                        }
                        Failure::Long => {
                            self.events.lock().expect("events").push("excess");
                            return Poll::Ready(Some(Ok(b"excess".to_vec())));
                        }
                        Failure::ConflictingLength => {
                            panic!("invalid length metadata must fail before polling the source");
                        }
                        Failure::Io | Failure::Cancelled => {}
                    }
                    self.events.lock().expect("events").push("error");
                    let error = match self.failure {
                        Failure::Io => StreamError::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "file truncated after prefix",
                        )),
                        Failure::Cancelled => StreamError::Cancelled,
                        Failure::Short | Failure::Long | Failure::ConflictingLength => {
                            unreachable!()
                        }
                    };
                    Poll::Ready(Some(Err(error)))
                }
                _ => panic!("failed source must not be polled again"),
            }
        }
    }

    impl Drop for FailingBody {
        fn drop(&mut self) {
            assert!(!self.released.load(Ordering::SeqCst));
            self.events.lock().expect("events").push("drop");
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct SkippedBackground {
        events: Arc<Mutex<Vec<&'static str>>>,
        released: Arc<AtomicBool>,
        discarded: Arc<AtomicUsize>,
        panic_on_drop: bool,
    }

    impl std::future::Future for SkippedBackground {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            self.events
                .lock()
                .expect("events")
                .push("background_polled");
            Poll::Ready(())
        }
    }

    impl Drop for SkippedBackground {
        fn drop(&mut self) {
            let event = if self.released.load(Ordering::SeqCst) {
                "background_drop_after_cleanup"
            } else if self.panic_on_drop {
                "background_drop_panic"
            } else {
                "background_drop"
            };
            self.events.lock().expect("events").push(event);
            self.discarded.fetch_add(1, Ordering::SeqCst);
            if self.panic_on_drop {
                panic!("intentional skipped background destructor failure");
            }
        }
    }

    fn response(
        ctx: &RequestContext,
        req: &mut Request,
        failure: Failure,
        events: Arc<Mutex<Vec<&'static str>>>,
        calls: &AtomicUsize,
    ) -> Response {
        if calls.fetch_add(1, Ordering::SeqCst) > 0 {
            events.lock().expect("events").push("next request");
            return Response::ok().body(ResponseBody::Bytes(b"next response".to_vec()));
        }
        let released = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let discarded = Arc::new(AtomicUsize::new(0));
        let cleanup_released = Arc::clone(&released);
        let cleanup_dropped = Arc::clone(&dropped);
        let cleanup_discarded = Arc::clone(&discarded);
        let cleanup_events = Arc::clone(&events);
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                assert!(
                    cleanup_dropped.load(Ordering::SeqCst),
                    "source must drop before dependency cleanup"
                );
                assert_eq!(
                    cleanup_discarded.load(Ordering::SeqCst),
                    2,
                    "all skipped jobs must drop before dependency cleanup"
                );
                assert!(!cleanup_released.swap(true, Ordering::SeqCst));
                cleanup_events.lock().expect("events").push("cleanup");
            })
        }));
        let background_events = Arc::clone(&events);
        let tasks = fastapi_core::BackgroundTasks::new();
        tasks.add(move || background_events.lock().expect("events").push("background"));
        for panic_on_drop in [true, false] {
            tasks.add_async(SkippedBackground {
                events: Arc::clone(&events),
                released: Arc::clone(&released),
                discarded: Arc::clone(&discarded),
                panic_on_drop,
            });
        }
        req.insert_extension(tasks);
        let response = Response::ok().body(ResponseBody::try_stream(FailingBody {
            step: 0,
            failure,
            events,
            released,
            dropped,
        }));
        match failure {
            Failure::Io | Failure::Cancelled => response,
            Failure::Short => response.header("content-length", b"8".to_vec()),
            Failure::Long => response.header("content-length", b"6".to_vec()),
            Failure::ConflictingLength => response
                .header("content-length", b"6".to_vec())
                .header("Content-Length", b"7".to_vec()),
        }
    }

    fn spawn(
        mode: u8,
        failure: Failure,
        events: Arc<Mutex<Vec<&'static str>>>,
        calls: Arc<AtomicUsize>,
    ) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
        if mode < 2 {
            let app = App::builder()
                .get("/", move |ctx: &RequestContext, req: &mut Request| {
                    std::future::ready(response(ctx, req, failure, Arc::clone(&events), &calls))
                })
                .build();
            return if mode == 0 {
                spawn_server(app)
            } else {
                spawn_server_handler(&(Arc::new(app) as Arc<dyn fastapi_core::Handler>))
            };
        }

        let server = Arc::new(TcpServer::new(ServerConfig::new("127.0.0.1:0")));
        let thread_server = Arc::clone(&server);
        let (addr_tx, addr_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = http2_test_runtime();
            runtime.block_on(async move {
                let cx = runtime_cx();
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                addr_tx
                    .send(listener.local_addr().expect("address"))
                    .expect("send address");
                let result = thread_server
                    .serve_on(&cx, listener, move |ctx, req| {
                        std::future::ready(response(
                            &ctx,
                            req,
                            failure,
                            Arc::clone(&events),
                            &calls,
                        ))
                    })
                    .await;
                assert!(
                    matches!(result, Err(fastapi_http::ServerError::Shutdown)),
                    "explicit drain must return Shutdown: {result:?}"
                );
            });
        });
        (
            server,
            addr_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("address"),
            thread,
        )
    }

    fn stop(server: &TcpServer, addr: SocketAddr, thread: std::thread::JoinHandle<()>) {
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("failed-stream server join");
    }

    fn expected_events(failure: Failure) -> Vec<&'static str> {
        let mut events = match failure {
            Failure::Io | Failure::Cancelled => vec!["body", "error"],
            Failure::Short => vec!["body", "end"],
            Failure::Long => vec!["body", "excess"],
            Failure::ConflictingLength => vec![],
        };
        events.extend([
            "drop",
            "background_drop_panic",
            "background_drop",
            "cleanup",
        ]);
        events
    }

    #[test]
    fn http1_failure_never_terminates_chunked_body_or_reuses_connection() {
        for mode in 0..3 {
            for failure in [
                Failure::Io,
                Failure::Cancelled,
                Failure::Short,
                Failure::Long,
                Failure::ConflictingLength,
            ] {
                let events = Arc::new(Mutex::new(Vec::new()));
                let calls = Arc::new(AtomicUsize::new(0));
                let (server, addr, thread) =
                    spawn(mode, failure, Arc::clone(&events), Arc::clone(&calls));
                let mut client = TcpStream::connect(addr).expect("connect");
                client
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("read timeout");
                client
                    .write_all(
                        b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nGET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .expect("pipelined requests");
                let mut wire = Vec::new();
                match client.read_to_end(&mut wire) {
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                        ) => {}
                    Err(error) => panic!("failed stream must close its connection: {error}"),
                }
                stop(&server, addr, thread);

                let wire = std::str::from_utf8(&wire).expect("ASCII response");
                let (head, body) = wire.split_once("\r\n\r\n").expect("response headers");
                assert!(head.starts_with("HTTP/1.1 200 OK"));
                assert!(head.contains("transfer-encoding: chunked"));
                let expected_body = if matches!(failure, Failure::ConflictingLength) {
                    ""
                } else {
                    "6\r\nprefix\r\n"
                };
                assert_eq!(
                    body, expected_body,
                    "failed transfer must contain neither a zero terminator nor a second response"
                );
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert_eq!(*events.lock().expect("events"), expected_events(failure));
            }
        }
    }

    #[test]
    fn http2_failure_resets_stream_without_success_end_and_cleans_up() {
        for mode in 0..3 {
            for failure in [
                Failure::Io,
                Failure::Cancelled,
                Failure::Short,
                Failure::Long,
                Failure::ConflictingLength,
            ] {
                let events = Arc::new(Mutex::new(Vec::new()));
                let calls = Arc::new(AtomicUsize::new(0));
                let (server, addr, thread) =
                    spawn(mode, failure, Arc::clone(&events), Arc::clone(&calls));
                let mut client = TcpStream::connect(addr).expect("connect");
                client
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("read timeout");
                client.write_all(PREFACE).expect("preface");
                write_frame(&mut client, 0x4, 0, 0, &[]);
                read_settings_handshake(&mut client);
                write_frame(&mut client, 0x4, 1, 0, &[]);
                let mut request = vec![0x82, 0x86, 0x84];
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut request,
                    b":authority",
                    b"localhost",
                );
                write_frame(&mut client, 0x1, 0x5, 1, &request);

                let (kind, flags, stream_id, head) = read_frame(&mut client);
                assert_eq!((kind, flags & 0x5, stream_id), (0x1, 0x4, 1));
                let headers = fastapi_http::http2::HpackDecoder::new()
                    .decode(&head)
                    .expect("response headers");
                assert!(headers.contains(&(b":status".to_vec(), b"200".to_vec())));
                let expected_length = match failure {
                    Failure::Short => Some(b"8".as_slice()),
                    Failure::Long => Some(b"6".as_slice()),
                    Failure::Io | Failure::Cancelled | Failure::ConflictingLength => None,
                };
                let lengths: Vec<_> = headers
                    .iter()
                    .filter(|(name, _)| name == b"content-length")
                    .map(|(_, value)| value.as_slice())
                    .collect();
                assert_eq!(lengths, expected_length.into_iter().collect::<Vec<_>>());
                if !matches!(failure, Failure::ConflictingLength) {
                    let (kind, flags, stream_id, prefix) = read_frame(&mut client);
                    assert_eq!((kind, flags, stream_id), (0x0, 0, 1));
                    assert_eq!(prefix, b"prefix");
                }
                let (kind, flags, stream_id, reset) = read_frame(&mut client);
                assert_eq!(
                    (kind, flags, stream_id),
                    (0x3, 0, 1),
                    "failed transfer must send RST_STREAM instead of DATA with END_STREAM"
                );
                let expected_code = match failure {
                    Failure::Cancelled => 0x8_u32,
                    Failure::Io | Failure::Short | Failure::Long | Failure::ConflictingLength => {
                        0x2_u32
                    }
                };
                assert_eq!(reset, expected_code.to_be_bytes());

                write_frame(&mut client, 0x1, 0x5, 3, &request);
                let (kind, flags, stream_id, head) = read_frame(&mut client);
                assert_eq!((kind, flags, stream_id), (0x1, 0x4, 3));
                let headers = fastapi_http::http2::HpackDecoder::new()
                    .decode(&head)
                    .expect("next response headers");
                assert!(headers.contains(&(b":status".to_vec(), b"200".to_vec())));
                assert_eq!(read_data_body(&mut client, 3), b"next response");
                client.shutdown(Shutdown::Both).expect("close client");
                stop(&server, addr, thread);

                assert_eq!(calls.load(Ordering::SeqCst), 2);
                let mut expected = expected_events(failure);
                expected.push("next request");
                assert_eq!(*events.lock().expect("events"), expected);
            }
        }
    }
}

mod receive_limits {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn echo(request: &mut Request, calls: &AtomicUsize) -> Response {
        calls.fetch_add(1, Ordering::SeqCst);
        let mut body = b"ok:".to_vec();
        body.extend_from_slice(&request.take_body().into_bytes());
        Response::ok().body(ResponseBody::Bytes(body))
    }

    fn spawn(
        mode: u8,
        config: ServerConfig,
        app_limit: usize,
        calls: Arc<AtomicUsize>,
    ) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
        // These probes intentionally admit application work only after full
        // body validation. Progressive admission is covered below separately.
        let server = Arc::new(TcpServer::new(
            config.with_body_streaming_threshold(usize::MAX),
        ));
        let thread_server = Arc::clone(&server);
        let (addr_tx, addr_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = http2_test_runtime();
            runtime.block_on(async move {
                let cx = runtime_cx();
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                if mode == 2 {
                    let _ = thread_server
                        .serve_on(&cx, listener, move |_, request| {
                            std::future::ready(echo(request, &calls))
                        })
                        .await;
                } else {
                    let app = Arc::new(
                        App::builder()
                            .config(fastapi_core::AppConfig::new().max_body_size(app_limit))
                            .post("/", move |_, request| {
                                std::future::ready(echo(request, &calls))
                            })
                            .build(),
                    );
                    if mode == 0 {
                        let _ = thread_server.serve_on_app(&cx, listener, app).await;
                    } else {
                        let handler: Arc<dyn fastapi_core::Handler> = app;
                        let _ = thread_server.serve_on_handler(&cx, listener, handler).await;
                    }
                }
            });
        });
        let addr = addr_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        (server, addr, thread)
    }

    fn stop(server: &TcpServer, addr: SocketAddr, thread: std::thread::JoinHandle<()>) {
        server.shutdown();
        drop(TcpStream::connect(addr));
        thread.join().expect("receive-limits server join");
    }

    fn connect(addr: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
    }

    fn handshake(addr: SocketAddr) -> TcpStream {
        let mut stream = connect(addr);
        stream.write_all(PREFACE).unwrap();
        write_frame(&mut stream, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut stream);
        write_frame(&mut stream, 0x4, 1, 0, &[]);
        stream
    }

    fn headers(content_length: Option<usize>) -> Vec<u8> {
        // Indexed POST, http, and /, followed by the required authority.
        let mut block = vec![0x83, 0x86, 0x84];
        fastapi_http::http2::hpack_encode_literal_without_indexing(
            &mut block,
            b":authority",
            b"localhost",
        );
        if let Some(length) = content_length {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut block,
                b"content-length",
                length.to_string().as_bytes(),
            );
        }
        block
    }

    fn wire_frame(kind: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
        let length = u32::try_from(payload.len()).unwrap().to_be_bytes();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&length[1..]);
        bytes.extend_from_slice(&[kind, flags]);
        bytes.extend_from_slice(&stream_id.to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn closed(stream: &mut TcpStream) -> Vec<u8> {
        let mut received = Vec::new();
        if let Err(error) = stream.read_to_end(&mut received) {
            assert!(
                matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ),
                "server must close the peer instead of waiting indefinitely: {error}"
            );
        }
        received
    }

    fn assert_echo(stream: &mut TcpStream, stream_id: u32, expected: &[u8]) {
        let block = read_header_block(stream, stream_id);
        let decoded = fastapi_http::http2::HpackDecoder::new()
            .decode(&block)
            .unwrap();
        assert!(decoded.contains(&(b":status".to_vec(), b"200".to_vec())));
        assert_eq!(read_data_body(stream, stream_id), expected);
    }

    fn assert_reset(stream: &mut TcpStream, stream_id: u32, code: u32) -> usize {
        let mut acknowledged_pings = 0;
        loop {
            let (kind, flags, id, payload) = read_frame(stream);
            if kind == 0x6 {
                assert_eq!((flags, id), (1, 0));
                assert_eq!(payload, b"progress");
                acknowledged_pings += 1;
                continue;
            }
            assert_eq!((kind, flags, id), (0x3, 0, stream_id));
            assert_eq!(payload, code.to_be_bytes());
            return acknowledged_pings;
        }
    }

    fn expect_headers(length: Option<usize>, expectation: &[u8]) -> Vec<u8> {
        let mut block = headers(length);
        fastapi_http::http2::hpack_encode_literal_without_indexing(
            &mut block,
            b"expect",
            expectation,
        );
        block
    }

    #[test]
    fn waiting_upload_receives_one_interim_response_before_data() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn(
                mode,
                ServerConfig::new("127.0.0.1:0"),
                512,
                Arc::clone(&calls),
            );
            let mut stream = handshake(addr);

            for (stream_id, length) in [(1, Some(4)), (3, None)] {
                let request = expect_headers(length, b"100-CoNtInUe");
                write_frame(&mut stream, 0x1, 0x4, stream_id, &request);
                let (kind, flags, id, block) = read_frame(&mut stream);
                assert_eq!((kind, flags, id), (0x1, 0x4, stream_id), "mode {mode}");
                let fields = fastapi_http::http2::HpackDecoder::new()
                    .decode(&block)
                    .unwrap();
                assert_eq!(fields, vec![(b":status".to_vec(), b"100".to_vec())]);

                // A client waiting for the interim response only now sends DATA.
                write_frame(&mut stream, 0x0, 0x1, stream_id, b"test");
                assert_echo(&mut stream, stream_id, b"ok:test");
            }

            // A request completed in its HEADERS goes straight to its final response.
            write_frame(
                &mut stream,
                0x1,
                0x5,
                5,
                &expect_headers(Some(0), b"100-continue"),
            );
            assert_echo(&mut stream, 5, b"ok:");
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            stream.shutdown(Shutdown::Both).unwrap();
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn unsupported_expectation_gets_a_final_refusal_before_data() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn(
                mode,
                ServerConfig::new("127.0.0.1:0"),
                512,
                Arc::clone(&calls),
            );
            let mut stream = handshake(addr);
            let request = expect_headers(Some(4), b"100-continue, other");
            write_frame(&mut stream, 0x1, 0x4, 1, &request);

            let fields = fastapi_http::http2::HpackDecoder::new()
                .decode(&read_header_block(&mut stream, 1))
                .unwrap();
            assert!(fields.contains(&(b":status".to_vec(), b"417".to_vec())));
            assert!(!read_data_body(&mut stream, 1).is_empty());
            assert_reset(&mut stream, 1, 0x0);
            assert_eq!(calls.load(Ordering::SeqCst), 0, "mode {mode}");
            write_frame(&mut stream, 0x1, 0x5, 3, &headers(Some(0)));
            assert_echo(&mut stream, 3, b"ok:");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "mode {mode}");
            stream.shutdown(Shutdown::Both).unwrap();
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn host_and_pre_body_policy_refuse_headers_without_waiting_for_data() {
        for mode in 0..3 {
            for denied_host in [true, false] {
                let calls = Arc::new(AtomicUsize::new(0));
                let validations = Arc::new(AtomicUsize::new(0));
                let observed = Arc::clone(&validations);
                let config = ServerConfig::new("127.0.0.1:0")
                    .with_request_read_timeout(Duration::from_secs(10))
                    .with_allowed_hosts(if denied_host {
                        ["elsewhere.example"]
                    } else {
                        ["localhost"]
                    })
                    .with_pre_body_validator(fastapi_http::FnValidator::new(
                        "deny upload",
                        move |request: &Request| {
                            observed.fetch_add(1, Ordering::SeqCst);
                            assert!(request.body().is_empty());
                            Err(Response::with_status(fastapi_core::StatusCode::FORBIDDEN)
                                .body(ResponseBody::Bytes(b"upload denied".to_vec())))
                        },
                    ));
                let (server, addr, thread) = spawn(mode, config, 512, Arc::clone(&calls));
                let mut stream = handshake(addr);
                // The client deliberately withholds the declared body.
                write_frame(
                    &mut stream,
                    0x1,
                    0x4,
                    1,
                    &expect_headers(Some(128), b"100-continue"),
                );
                let block = read_header_block(&mut stream, 1);
                let decoded = fastapi_http::http2::HpackDecoder::new()
                    .decode(&block)
                    .unwrap();
                let status = if denied_host { b"400" } else { b"403" };
                assert!(decoded.contains(&(b":status".to_vec(), status.to_vec())));
                assert!(!read_data_body(&mut stream, 1).is_empty());
                assert_reset(&mut stream, 1, 0x0);
                // This policy rejects every route. A PING proves that only
                // the refused upload closed, without bypassing that policy.
                write_frame(&mut stream, 0x6, 0, 0, b"policy?!");
                assert_eq!(read_frame(&mut stream), (0x6, 1, 0, b"policy?!".to_vec()));
                assert_eq!(calls.load(Ordering::SeqCst), 0, "mode {mode}");
                assert_eq!(
                    validations.load(Ordering::SeqCst),
                    usize::from(!denied_host),
                    "Host policy must run before custom validators"
                );
                stream.shutdown(Shutdown::Both).unwrap();
                stop(&server, addr, thread);
            }
        }
    }

    #[test]
    fn graceful_peer_goaway_during_upload_finishes_the_admitted_request() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn(
                mode,
                ServerConfig::new("127.0.0.1:0"),
                512,
                Arc::clone(&calls),
            );
            let mut stream = handshake(addr);
            write_frame(&mut stream, 1, 4, 1, &headers(Some(4)));
            write_frame(&mut stream, 0, 0, 1, b"ab");
            write_frame(&mut stream, 7, 0, 0, &[0; 8]); // NO_ERROR, no server-initiated streams
            assert_eq!(
                read_frame(&mut stream),
                (7, 0, 0, vec![0, 0, 0, 1, 0, 0, 0, 0])
            );
            write_frame(&mut stream, 6, 0, 0, b"draining");
            assert_eq!(read_frame(&mut stream), (6, 1, 0, b"draining".to_vec()));
            write_frame(&mut stream, 0, 1, 1, b"cd");
            assert_echo(&mut stream, 1, b"ok:abcd");
            assert_connection_closed(&mut stream);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn completed_body_validators_still_run_and_leave_consumed_streams_reusable() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let validations = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&validations);
            let config = ServerConfig::new("127.0.0.1:0").with_pre_body_validator(
                fastapi_http::FnValidator::new("body-aware policy", move |request: &Request| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    if let fastapi_core::Body::Bytes(body) = request.body()
                        && body.as_slice() == b"reject"
                    {
                        Err(
                            Response::with_status(fastapi_core::StatusCode::UNPROCESSABLE_ENTITY)
                                .body(ResponseBody::Bytes(b"body denied".to_vec())),
                        )
                    } else {
                        Ok(())
                    }
                }),
            );
            let (server, addr, thread) = spawn(mode, config, 512, Arc::clone(&calls));
            let mut stream = handshake(addr);
            write_frame(&mut stream, 0x1, 0x4, 1, &headers(Some(6)));
            write_frame(&mut stream, 0x0, 0x1, 1, b"reject");
            let block = read_header_block(&mut stream, 1);
            let decoded = fastapi_http::http2::HpackDecoder::new()
                .decode(&block)
                .unwrap();
            assert!(decoded.contains(&(b":status".to_vec(), b"422".to_vec())));
            assert_eq!(read_data_body(&mut stream, 1), b"body denied");
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert_eq!(validations.load(Ordering::SeqCst), 2);

            write_frame(&mut stream, 0x1, 0x4, 3, &headers(Some(2)));
            write_frame(&mut stream, 0x0, 0x1, 3, b"ok");
            assert_echo(&mut stream, 3, b"ok:ok");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(validations.load(Ordering::SeqCst), 4);
            stream.shutdown(Shutdown::Both).unwrap();
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn peer_settings_do_not_change_inbound_hpack_limits_in_any_server_mode() {
        fn with_settings(addr: SocketAddr, settings: &[(u16, u32)]) -> TcpStream {
            let mut stream = connect(addr);
            stream.write_all(PREFACE).unwrap();
            let mut payload = Vec::new();
            for (id, value) in settings {
                payload.extend_from_slice(&id.to_be_bytes());
                payload.extend_from_slice(&value.to_be_bytes());
            }
            write_frame(&mut stream, 0x4, 0, 0, &payload);
            read_settings_handshake(&mut stream);
            write_frame(&mut stream, 0x4, 1, 0, &[]);
            stream
        }

        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn(
                mode,
                ServerConfig::new("127.0.0.1:0"),
                512,
                Arc::clone(&calls),
            );

            // A peer's HEADER_TABLE_SIZE controls our response encoder, not
            // the decoder of requests. Its zero setting cannot evict inbound
            // entries that remain within our advertised 4096-byte table.
            let mut stream = with_settings(addr, &[(0x1, 0)]);
            let mut first = headers(Some(0));
            first.extend_from_slice(&[0x40, 9]); // Incremental literal, new name.
            first.extend_from_slice(b"x-dynamic");
            first.push(8);
            first.extend_from_slice(b"retained");
            write_frame(&mut stream, 0x1, 0x5, 1, &first);
            assert_echo(&mut stream, 1, b"ok:");
            let mut next = headers(Some(0));
            next.push(0xbe); // Dynamic index 62, after the 61 static entries.
            write_frame(&mut stream, 0x1, 0x5, 3, &next);
            assert_echo(&mut stream, 3, b"ok:");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "mode {mode}: inbound dynamic table"
            );
            stream.shutdown(Shutdown::Both).unwrap();
            drop(stream);

            // MAX_HEADER_LIST_SIZE is likewise the peer's response preference.
            // It cannot lower our independently configured request-head limit.
            let mut stream = with_settings(addr, &[(0x6, 0)]);
            write_frame(&mut stream, 0x1, 0x5, 1, &headers(Some(0)));
            assert_echo(&mut stream, 1, b"ok:");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                3,
                "mode {mode}: peer zero list limit"
            );
            stream.shutdown(Shutdown::Both).unwrap();
            drop(stream);

            // Nor may a peer raise our decoded request limit. This fits in
            // one small frame but expands beyond 64 KiB: each indexed
            // accept-encoding entry contributes name + value + 32 bytes.
            let mut stream = with_settings(addr, &[(0x6, u32::MAX)]);
            let mut expanded = headers(Some(0));
            expanded.extend_from_slice(&[0x90; 2000]);
            write_frame(&mut stream, 0x1, 0x5, 1, &expanded);
            closed(&mut stream);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                3,
                "mode {mode}: oversized decoded request dispatched"
            );
            drop(stream);

            // HPACK size updates describe the inbound encoder's table but
            // remain bounded by OUR advertised maximum, regardless of the
            // peer's SETTINGS_HEADER_TABLE_SIZE for responses.
            let mut stream = with_settings(addr, &[(0x1, u32::MAX)]);
            let mut oversized_table = vec![0x3f, 0xe2, 0x1f]; // Size update 4097.
            oversized_table.extend_from_slice(&headers(Some(0)));
            write_frame(&mut stream, 0x1, 0x5, 1, &oversized_table);
            closed(&mut stream);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                3,
                "mode {mode}: oversized HPACK table dispatched"
            );
            drop(stream);

            stop(&server, addr, thread);
        }
    }

    #[test]
    fn content_length_is_reconciled_before_dispatch_in_every_server_mode() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn(
                mode,
                ServerConfig::new("127.0.0.1:0"),
                512,
                Arc::clone(&calls),
            );
            let mut stream = handshake(addr);
            for (stream_id, length) in [(1, Some(3)), (3, None), (5, Some(0))] {
                let empty = length == Some(0);
                write_frame(
                    &mut stream,
                    0x1,
                    if empty { 0x5 } else { 0x4 },
                    stream_id,
                    &headers(length),
                );
                if !empty {
                    write_frame(&mut stream, 0x0, 0, stream_id, b"a");
                    write_frame(&mut stream, 0x0, 1, stream_id, b"bc");
                }
                assert_echo(
                    &mut stream,
                    stream_id,
                    if empty { b"ok:" } else { b"ok:abc" },
                );
            }
            stream.shutdown(Shutdown::Both).unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 3);

            // A full DATA frame may overflow before END_STREAM. Both that
            // case and final underflow must reject without calling a handler.
            let invalid: &[(usize, bool, &[(&[u8], bool)])] = &[
                (3, true, &[]),
                (2, false, &[(b"abc", true)]),
                (4, false, &[(b"abc", true)]),
                (0, false, &[(b"a", true)]),
                (2, false, &[(b"a", false), (b"bc", false)]),
                (3, false, &[(b"a", false), (b"b", true)]),
            ];
            for &(length, end_headers, data) in invalid {
                let calls_before = calls.load(Ordering::SeqCst);
                let mut stream = handshake(addr);
                write_frame(
                    &mut stream,
                    0x1,
                    if end_headers { 0x5 } else { 0x4 },
                    1,
                    &headers(Some(length)),
                );
                for &(chunk, end_stream) in data {
                    write_frame(&mut stream, 0x0, u8::from(end_stream), 1, chunk);
                }
                assert_reset(&mut stream, 1, 0x1);
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    calls_before,
                    "mode {mode}, length {length}"
                );
                write_frame(&mut stream, 0x1, 0x5, 3, &headers(Some(0)));
                assert_echo(&mut stream, 3, b"ok:");
                assert_eq!(calls.load(Ordering::SeqCst), calls_before + 1);
                stream.shutdown(Shutdown::Both).unwrap();
            }
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn declared_oversize_is_rejected_before_waiting_for_data() {
        for (mode, app_limit, transport_body_budget) in [
            (0, 3, 512),
            (1, 3, 512),
            (0, 512, 3),
            (1, 512, 3),
            (2, 512, 3),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut config =
                ServerConfig::new("127.0.0.1:0").with_request_read_timeout(Duration::from_secs(10));
            // POST / with authority, Content-Length: 4 and Expect: 100-continue
            // costs 272 decoded field-list bytes before its body begins.
            config.parse_limits.max_request_size = 272 + transport_body_budget;
            let (server, addr, thread) = spawn(mode, config, app_limit, Arc::clone(&calls));
            let mut stream = handshake(addr);
            // No DATA and no END_STREAM: only declared-length admission can
            // close this request before the much longer read deadline.
            write_frame(
                &mut stream,
                0x1,
                0x4,
                1,
                &expect_headers(Some(4), b"100-continue"),
            );
            let fields = fastapi_http::http2::HpackDecoder::new()
                .decode(&read_header_block(&mut stream, 1))
                .unwrap();
            assert!(fields.contains(&(b":status".to_vec(), b"413".to_vec())));
            assert!(!read_data_body(&mut stream, 1).is_empty());
            assert_reset(&mut stream, 1, 0x0);
            assert_eq!(calls.load(Ordering::SeqCst), 0, "mode {mode}");
            write_frame(&mut stream, 0x1, 0x5, 3, &headers(Some(0)));
            assert_echo(&mut stream, 3, b"ok:");
            assert_eq!(calls.load(Ordering::SeqCst), 1, "mode {mode}");
            stream.shutdown(Shutdown::Both).unwrap();

            let mut stream = handshake(addr);
            write_frame(&mut stream, 0x1, 0x4, 1, &headers(None));
            // Without the length and expectation fields this head costs 175
            // bytes. Exceed the same total budget, or the tighter App policy,
            // by one byte; every dispatch mode must still refuse before echo.
            let body_budget = (97 + transport_body_budget).min(app_limit);
            write_frame(&mut stream, 0x0, 0x1, 1, &vec![b'x'; body_budget + 1]);
            assert_reset(&mut stream, 1, 0x1);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "unannounced body, mode {mode}"
            );
            write_frame(&mut stream, 0x1, 0x5, 3, &headers(Some(0)));
            assert_echo(&mut stream, 3, b"ok:");
            assert_eq!(calls.load(Ordering::SeqCst), 2, "mode {mode}");
            stream.shutdown(Shutdown::Both).unwrap();
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn padded_data_counts_padding_for_flow_control_and_only_content_for_length() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn(
                mode,
                ServerConfig::new("127.0.0.1:0"),
                512,
                Arc::clone(&calls),
            );
            let mut stream = handshake(addr);
            write_frame(&mut stream, 0x1, 0x4, 1, &headers(Some(128)));
            let mut padded = vec![0; 256];
            padded[0] = 254;
            padded[1] = b'x';
            for index in 0..128 {
                write_frame(
                    &mut stream,
                    0x0,
                    if index == 127 { 0x9 } else { 0x8 },
                    1,
                    &padded,
                );
            }
            // 128 content bytes consume 32 KiB of HTTP/2 flow-control credit.
            for stream_id in [0, 1] {
                let (kind, _, actual_stream, payload) = read_frame(&mut stream);
                assert_eq!((kind, actual_stream), (0x8, stream_id));
                assert_eq!(payload, 32_768_u32.to_be_bytes());
            }
            let mut expected = b"ok:".to_vec();
            expected.extend_from_slice(&[b'x'; 128]);
            assert_echo(&mut stream, 1, &expected);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            stream.shutdown(Shutdown::Both).unwrap();
            stop(&server, addr, thread);
        }
    }
    #[test]
    fn receive_deadline_bounds_preface_settings_headers_and_body_stalls() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let config = ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::from_secs(2))
                .with_request_read_timeout(Duration::from_millis(250));
            let (server, addr, thread) = spawn(mode, config, 512, Arc::clone(&calls));
            for phase in [
                "preface",
                "settings",
                "partial settings",
                "frame header",
                "headers payload",
                "continuation",
                "body",
                "partial data",
            ] {
                let calls_before = calls.load(Ordering::SeqCst);
                let mut stream = if matches!(phase, "preface" | "settings" | "partial settings") {
                    connect(addr)
                } else {
                    handshake(addr)
                };
                let started = Instant::now();
                match phase {
                    "preface" => stream.write_all(&PREFACE[..6]).unwrap(),
                    "settings" => stream.write_all(PREFACE).unwrap(),
                    "partial settings" => {
                        stream.write_all(PREFACE).unwrap();
                        let bytes = wire_frame(0x4, 0, 0, &[0, 3, 0, 0, 0, 1]);
                        stream.write_all(&bytes[..10]).unwrap();
                    }
                    "frame header" | "headers payload" => {
                        let bytes = wire_frame(0x1, 0x5, 1, &headers(Some(0)));
                        let length = if phase == "frame header" { 4 } else { 10 };
                        stream.write_all(&bytes[..length]).unwrap();
                    }
                    "continuation" => {
                        write_frame(&mut stream, 0x1, 0x1, 1, &headers(Some(0)));
                    }
                    "body" | "partial data" => {
                        write_frame(&mut stream, 0x1, 0x4, 1, &headers(Some(3)));
                        if phase == "partial data" {
                            let bytes = wire_frame(0x0, 0x1, 1, b"abc");
                            stream.write_all(&bytes[..10]).unwrap();
                        }
                    }
                    _ => unreachable!(),
                }
                if phase == "body" {
                    assert_reset(&mut stream, 1, 0x8);
                } else {
                    // An incomplete frame or field section cannot be isolated
                    // from the connection's framing and compression state.
                    closed(&mut stream);
                }
                assert!(
                    started.elapsed() >= Duration::from_millis(100),
                    "mode {mode}, {phase}: must wait for the actual read deadline"
                );
                assert!(
                    started.elapsed() < Duration::from_secs(1),
                    "mode {mode}, {phase}: the 250 ms read deadline must remain bounded"
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    calls_before,
                    "mode {mode}, {phase}"
                );
                if phase == "body" {
                    write_frame(&mut stream, 0x1, 0x5, 3, &headers(Some(0)));
                    assert_echo(&mut stream, 3, b"ok:");
                    assert_eq!(calls.load(Ordering::SeqCst), calls_before + 1);
                    stream.shutdown(Shutdown::Both).unwrap();
                }
            }
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn control_frames_and_partial_body_progress_do_not_renew_the_deadline() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let config = ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::from_secs(2))
                .with_request_read_timeout(Duration::from_millis(400));
            let (server, addr, thread) = spawn(mode, config, 512, Arc::clone(&calls));
            let mut stream = handshake(addr);
            let started = Instant::now();
            write_frame(&mut stream, 0x1, 0x4, 1, &headers(Some(2)));
            let mut writer = stream.try_clone().unwrap();
            let stop_sending = Arc::new(AtomicBool::new(false));
            let sender_stop = Arc::clone(&stop_sending);
            let sender = std::thread::spawn(move || {
                let ping = wire_frame(0x6, 0, 0, b"progress");
                let mut sent_pings = 0;
                for index in 0..30 {
                    if sender_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let packet = if index == 3 {
                        // Some real body progress still cannot reset the total budget.
                        wire_frame(0x0, 0, 1, b"a")
                    } else {
                        ping.clone()
                    };
                    if writer.write_all(&packet).is_err() {
                        break;
                    }
                    if index != 3 {
                        sent_pings += 1;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                sent_pings
            });
            let acknowledged_pings = assert_reset(&mut stream, 1, 0x8);
            let elapsed = started.elapsed();
            stop_sending.store(true, Ordering::SeqCst);
            let sent_pings = sender.join().unwrap();
            for _ in acknowledged_pings..sent_pings {
                assert_eq!(read_frame(&mut stream), (0x6, 1, 0, b"progress".to_vec()));
            }
            assert!(elapsed >= Duration::from_millis(200), "mode {mode}");
            assert!(
                elapsed < Duration::from_secs(1),
                "mode {mode}: continued control frames extended the 400 ms deadline to {elapsed:?}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            write_frame(&mut stream, 0x1, 0x5, 3, &headers(Some(0)));
            assert_echo(&mut stream, 3, b"ok:");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            stream.shutdown(Shutdown::Both).unwrap();
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn idle_time_does_not_consume_a_fresh_requests_read_budget() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let config = ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::from_secs(2))
                .with_request_read_timeout(Duration::from_millis(200));
            let (server, addr, thread) = spawn(mode, config, 512, Arc::clone(&calls));
            let mut stream = handshake(addr);
            for stream_id in [1, 3] {
                std::thread::sleep(Duration::from_millis(350));
                write_frame(&mut stream, 0x1, 0x5, stream_id, &headers(Some(0)));
                assert_echo(&mut stream, stream_id, b"ok:");
            }
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            stream.shutdown(Shutdown::Both).unwrap();
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn blocked_response_allows_delayed_credit_and_bounds_partial_control_frames() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let config = ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::from_secs(2))
                .with_request_read_timeout(Duration::from_millis(250));
            let (server, addr, thread) = spawn(mode, config, 512, Arc::clone(&calls));
            for partial in [false, true] {
                let mut stream = connect(addr);
                h2_handshake_with_window(&mut stream, 0);
                write_frame(&mut stream, 0x1, 0x5, 1, &headers(Some(0)));
                let _ = read_header_block(&mut stream, 1);
                let update = wire_frame(0x8, 0, 1, &3_u32.to_be_bytes());
                if partial {
                    stream.write_all(&update[..10]).unwrap();
                    assert!(closed(&mut stream).is_empty());
                } else {
                    // An idle client can grant credit after a full request-read budget.
                    std::thread::sleep(Duration::from_millis(400));
                    stream.write_all(&update).unwrap();
                    assert_eq!(read_data_body(&mut stream, 1), b"ok:");
                    stream.shutdown(Shutdown::Both).unwrap();
                }
            }
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            stop(&server, addr, thread);
        }
    }

    #[test]
    fn keep_alive_bounds_idle_http2_even_without_a_request_read_limit() {
        for mode in 0..3 {
            let calls = Arc::new(AtomicUsize::new(0));
            let config = ServerConfig::new("127.0.0.1:0")
                .with_keep_alive_timeout(Duration::from_millis(250));
            let (server, addr, thread) = spawn(mode, config, 512, Arc::clone(&calls));
            let mut stream = handshake(addr);
            let started = Instant::now();
            closed(&mut stream);
            assert!(
                started.elapsed() >= Duration::from_millis(100),
                "mode {mode}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            stop(&server, addr, thread);
        }
    }
}

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

fn http2_test_runtime() -> asupersync::runtime::Runtime {
    let reactor = create_reactor().expect("HTTP/2 test reactor must build");
    RuntimeBuilder::current_thread()
        .with_reactor(reactor)
        .build()
        .expect("HTTP/2 test runtime must build")
}

fn runtime_cx() -> asupersync::Cx {
    asupersync::Cx::current().expect("HTTP/2 test runtime must install an ambient Cx")
}

fn write_frame(stream: &mut TcpStream, frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) {
    assert!(stream_id & 0x8000_0000 == 0, "reserved bit must be clear");
    assert!(
        payload.len() <= 0x00FF_FFFF,
        "payload too large for test helper"
    );

    let len = u32::try_from(payload.len()).expect("payload len must fit u32");
    let mut header = [0u8; 9];
    header[0] = ((len >> 16) & 0xff) as u8;
    header[1] = ((len >> 8) & 0xff) as u8;
    header[2] = (len & 0xff) as u8;
    header[3] = frame_type;
    header[4] = flags;
    header[5..9].copy_from_slice(&stream_id.to_be_bytes());

    stream.write_all(&header).expect("write frame header");
    stream.write_all(payload).expect("write frame payload");
}

fn read_exact(stream: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    stream.read_exact(&mut out).expect("read_exact");
    out
}

fn read_frame(stream: &mut TcpStream) -> (u8, u8, u32, Vec<u8>) {
    let hdr = read_exact(stream, 9);
    let len = (u32::from(hdr[0]) << 16) | (u32::from(hdr[1]) << 8) | u32::from(hdr[2]);
    let frame_type = hdr[3];
    let flags = hdr[4];
    let stream_id = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) & 0x7FFF_FFFF;
    let payload = read_exact(stream, len as usize);
    (frame_type, flags, stream_id, payload)
}

fn spawn_server(app: App) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    spawn_server_with_config(app, ServerConfig::new("127.0.0.1:0"))
}

fn spawn_server_with_config(
    app: App,
    config: ServerConfig,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    // Legacy protocol probes use synchronous handlers that inspect a complete
    // body. The progressive_uploads fixtures exercise the streaming defaults.
    let server = Arc::new(TcpServer::new(
        config.with_body_streaming_threshold(usize::MAX),
    ));
    let app = Arc::new(app);
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let app = Arc::clone(&app);
        std::thread::spawn(move || {
            let rt = http2_test_runtime();
            rt.block_on(async move {
                let cx = runtime_cx();
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind must succeed");
                let local_addr = listener.local_addr().expect("local_addr must work");
                addr_tx.send(local_addr).expect("addr send must succeed");

                let _ = server.serve_on_app(&cx, listener, app).await;
            });
        })
    };

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must report addr");

    (server, addr, server_thread)
}

fn spawn_server_handler(
    handler: &Arc<dyn fastapi_core::Handler>,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    spawn_server_handler_with_config(handler, ServerConfig::new("127.0.0.1:0"))
}

fn spawn_server_handler_with_config(
    handler: &Arc<dyn fastapi_core::Handler>,
    config: ServerConfig,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    let server = Arc::new(TcpServer::new(
        config.with_body_streaming_threshold(usize::MAX),
    ));
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        let handler = Arc::clone(handler);
        std::thread::spawn(move || {
            let rt = http2_test_runtime();
            rt.block_on(async move {
                let cx = runtime_cx();
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind must succeed");
                let local_addr = listener.local_addr().expect("local_addr must work");
                addr_tx.send(local_addr).expect("addr send must succeed");

                let _ = server.serve_on_handler(&cx, listener, handler).await;
            });
        })
    };

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must report addr");

    (server, addr, server_thread)
}

fn spawn_server_closure() -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    spawn_server_closure_with_config(ServerConfig::new("127.0.0.1:0"))
}

fn spawn_server_closure_with_config(
    config: ServerConfig,
) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
    let server = Arc::new(TcpServer::new(
        config.with_body_streaming_threshold(usize::MAX),
    ));
    let (addr_tx, addr_rx) = mpsc::channel::<SocketAddr>();

    let server_thread = {
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            let rt = http2_test_runtime();
            rt.block_on(async move {
                let cx = runtime_cx();
                let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind must succeed");
                let local_addr = listener.local_addr().expect("local_addr must work");
                addr_tx.send(local_addr).expect("addr send must succeed");

                let _ = server
                    .serve_on(&cx, listener, |_ctx: RequestContext, req: &mut Request| {
                        let mut response =
                            Response::ok().body(ResponseBody::Bytes(b"closure-path-ok".to_vec()));
                        if let Some(peer) =
                            req.get_extension::<fastapi_core::middleware::RemoteAddr>()
                        {
                            response =
                                response.header("x-peer-addr", peer.to_string().into_bytes());
                        }
                        std::future::ready(response)
                    })
                    .await;
            });
        })
    };

    let addr = addr_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must report addr");

    (server, addr, server_thread)
}

fn read_settings_handshake(stream: &mut TcpStream) {
    let mut saw_settings = false;
    let mut saw_ack = false;
    for _ in 0..8 {
        let (ty, flags, sid, _payload) = read_frame(stream);
        if ty == 0x4 && sid == 0 && (flags & 0x1) == 0 {
            saw_settings = true;
        } else if ty == 0x4 && sid == 0 && (flags & 0x1) != 0 {
            saw_ack = true;
        }
        if saw_settings && saw_ack {
            break;
        }
    }
    assert!(saw_settings, "expected server SETTINGS");
    assert!(saw_ack, "expected server SETTINGS ack for client SETTINGS");
}

fn read_header_block(stream: &mut TcpStream, stream_id: u32) -> Vec<u8> {
    let mut block = Vec::new();
    loop {
        let (ty, flags, sid, payload) = read_frame(stream);
        if sid != stream_id {
            continue;
        }
        if ty == 0x1 || ty == 0x9 {
            block.extend_from_slice(&payload);
            if (flags & 0x4) != 0 {
                break;
            }
        }
    }
    block
}

fn read_data_body(stream: &mut TcpStream, stream_id: u32) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let (ty, flags, sid, payload) = read_frame(stream);
        if sid != stream_id {
            continue;
        }
        if ty != 0x0 {
            continue;
        }
        body.extend_from_slice(&payload);
        if (flags & 0x1) != 0 {
            break;
        }
    }
    body
}

fn window_update_payload(increment: u32) -> [u8; 4] {
    assert!(
        (1..=0x7FFF_FFFF).contains(&increment),
        "WINDOW_UPDATE increment must be 1..=2^31-1"
    );
    increment.to_be_bytes()
}

fn rst_stream_payload(error_code: u32) -> [u8; 4] {
    error_code.to_be_bytes()
}

fn priority_payload(dependency_stream_id: u32, weight: u8) -> [u8; 5] {
    assert!(
        dependency_stream_id & 0x8000_0000 == 0,
        "priority dependency reserved bit must be clear"
    );
    let mut payload = [0u8; 5];
    payload[..4].copy_from_slice(&dependency_stream_id.to_be_bytes());
    payload[4] = weight;
    payload
}

fn assert_connection_closed(stream: &mut TcpStream) {
    let mut probe = [0u8; 1];
    match stream.read(&mut probe) {
        // Graceful FIN — what Linux/macOS produce when the server closes
        // after surfacing a protocol violation.
        Ok(0) => {}
        Ok(n) => panic!("expected peer connection close, got {n} bytes: {probe:?}"),
        // Windows surfaces an abortive close as `ECONNRESET` rather than EOF
        // when the server drops the socket without first half-closing. Either
        // outcome means the peer hung up, which is what this assertion exists
        // to verify.
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionAborted => {}
        Err(err) => panic!("read after protocol violation: {err:?}"),
    }
}

#[test]
fn http2_h2c_prior_knowledge_get_root() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"hello".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    // Client preface + SETTINGS.
    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]); // SETTINGS

    // Read server SETTINGS and server ACK for our SETTINGS (order may vary).
    read_settings_handshake(&mut stream);

    // ACK server SETTINGS.
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // HEADERS for GET / using RFC 7541 C.2.1 "First Request" header block.
    // :method=GET, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 1, &header_block); // HEADERS | END_STREAM | END_HEADERS

    // Read response HEADERS (+ optional CONTINUATION) then DATA until END_STREAM.
    let resp_header_block = read_header_block(&mut stream, 1);

    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"hello");

    let _ = stream.shutdown(Shutdown::Both);

    // Stop the server and wake accept() with a dummy connection.
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_handler_path_allows_interleaved_ping_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"handler-path-ok".to_vec()))
            },
        )
        .build();

    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let ping_payload = b"pingpong";
    write_frame(&mut stream, 0x6, 0x0, 0, ping_payload); // PING
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let (ty, flags, sid, payload) = read_frame(&mut stream);
    assert_eq!(ty, 0x6, "expected PING ack before response frames");
    assert_eq!(flags & 0x1, 0x1, "PING ack flag must be set");
    assert_eq!(sid, 0, "PING must be on stream 0");
    assert_eq!(payload, ping_payload);

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"handler-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_closure_path_allows_interleaved_ping_while_reading_body() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let ping_payload = b"pingpong";
    write_frame(&mut stream, 0x6, 0x0, 0, ping_payload); // PING
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let (ty, flags, sid, payload) = read_frame(&mut stream);
    assert_eq!(ty, 0x6, "expected PING ack before response frames");
    assert_eq!(flags & 0x1, 0x1, "PING ack flag must be set");
    assert_eq!(sid, 0, "PING must be on stream 0");
    assert_eq!(payload, ping_payload);

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"closure-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_app_path_allows_interleaved_window_update_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"app-path-ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let wu = window_update_payload(1024);
    write_frame(&mut stream, 0x8, 0x0, 0, &wu); // WINDOW_UPDATE
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"app-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_handler_path_allows_interleaved_window_update_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"handler-path-ok".to_vec()))
            },
        )
        .build();

    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let wu = window_update_payload(1024);
    write_frame(&mut stream, 0x8, 0x0, 0, &wu); // WINDOW_UPDATE
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"handler-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_closure_path_allows_interleaved_window_update_while_reading_body() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let wu = window_update_payload(1024);
    write_frame(&mut stream, 0x8, 0x0, 0, &wu); // WINDOW_UPDATE
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"closure-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_app_path_allows_interleaved_priority_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"app-path-ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let prio = priority_payload(0, 16);
    write_frame(&mut stream, 0x2, 0x0, 1, &prio); // PRIORITY
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"app-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_handler_path_allows_interleaved_priority_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"handler-path-ok".to_vec()))
            },
        )
        .build();

    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let prio = priority_payload(0, 16);
    write_frame(&mut stream, 0x2, 0x0, 1, &prio); // PRIORITY
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"handler-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_closure_path_allows_interleaved_priority_while_reading_body() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    let prio = priority_payload(0, 16);
    write_frame(&mut stream, 0x2, 0x0, 1, &prio); // PRIORITY
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"closure-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_app_path_allows_interleaved_unknown_extension_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"app-path-ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    write_frame(&mut stream, 0xA, 0x0, 1, b"ext"); // unknown extension frame
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"app-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_handler_path_allows_interleaved_unknown_extension_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"handler-path-ok".to_vec()))
            },
        )
        .build();

    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    write_frame(&mut stream, 0xA, 0x0, 1, b"ext"); // unknown extension frame
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"handler-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_closure_path_allows_interleaved_unknown_extension_while_reading_body() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // :method=POST, :scheme=http, :path=/, :authority=www.example.com
    let header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &header_block); // HEADERS | END_HEADERS (no END_STREAM)

    write_frame(&mut stream, 0xA, 0x0, 1, b"ext"); // unknown extension frame
    write_frame(&mut stream, 0x0, 0x1, 1, b"abc"); // DATA | END_STREAM

    let resp_header_block = read_header_block(&mut stream, 1);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200, got: {decoded:?}"
    );

    let body = read_data_body(&mut stream, 1);
    assert_eq!(body, b"closure-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_app_path_rejects_non_empty_settings_ack_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"app-path-ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block); // HEADERS | END_HEADERS
    write_frame(&mut stream, 0x4, 0x1, 0, &[0, 0, 0, 0, 0, 0]); // invalid SETTINGS ACK payload

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_handler_path_rejects_non_empty_settings_ack_while_reading_body() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"handler-path-ok".to_vec()))
            },
        )
        .build();

    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block); // HEADERS | END_HEADERS
    write_frame(&mut stream, 0x4, 0x1, 0, &[0, 0, 0, 0, 0, 0]); // invalid SETTINGS ACK payload

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_closure_path_rejects_non_empty_settings_ack_while_reading_body() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block); // HEADERS | END_HEADERS
    write_frame(&mut stream, 0x4, 0x1, 0, &[0, 0, 0, 0, 0, 0]); // invalid SETTINGS ACK payload

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_app_path_allows_interleaved_rst_stream_and_continues_next_stream() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"app-path-ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block); // HEADERS | END_HEADERS

    let rst = rst_stream_payload(0x8); // CANCEL
    write_frame(&mut stream, 0x3, 0x0, 1, &rst); // RST_STREAM stream=1

    let get_header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 3, &get_header_block); // HEADERS | END_STREAM | END_HEADERS

    let resp_header_block = read_header_block(&mut stream, 3);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200 on stream 3, got: {decoded:?}"
    );
    let body = read_data_body(&mut stream, 3);
    assert_eq!(body, b"app-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_handler_path_allows_interleaved_rst_stream_and_continues_next_stream() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"handler-path-ok".to_vec()))
            },
        )
        .build();

    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block); // HEADERS | END_HEADERS

    let rst = rst_stream_payload(0x8); // CANCEL
    write_frame(&mut stream, 0x3, 0x0, 1, &rst); // RST_STREAM stream=1

    let get_header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 3, &get_header_block); // HEADERS | END_STREAM | END_HEADERS

    let resp_header_block = read_header_block(&mut stream, 3);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200 on stream 3, got: {decoded:?}"
    );
    let body = read_data_body(&mut stream, 3);
    assert_eq!(body, b"handler-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_closure_path_allows_interleaved_rst_stream_and_continues_next_stream() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block); // HEADERS | END_HEADERS

    let rst = rst_stream_payload(0x8); // CANCEL
    write_frame(&mut stream, 0x3, 0x0, 1, &rst); // RST_STREAM stream=1

    let get_header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 3, &get_header_block); // HEADERS | END_STREAM | END_HEADERS

    let resp_header_block = read_header_block(&mut stream, 3);
    let mut dec = fastapi_http::http2::HpackDecoder::new();
    let decoded = dec
        .decode(&resp_header_block)
        .expect("decode response headers");
    assert!(
        decoded.contains(&(b":status".to_vec(), b"200".to_vec())),
        "expected :status 200 on stream 3, got: {decoded:?}"
    );
    let body = read_data_body(&mut stream, 3);
    assert_eq!(body, b"closure-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

// ---------------------------------------------------------------------------
// Flow-control: verify that the server emits WINDOW_UPDATE frames when the
// client sends a large request body (80 KiB split across 16 KiB DATA chunks).
// ---------------------------------------------------------------------------

/// Send an 80 KiB POST body and collect any WINDOW_UPDATE frames the server
/// emits while processing the request (app path).
#[test]
fn http2_app_path_emits_window_updates_for_large_body() {
    let app = App::builder()
        .post("/", |_ctx: &RequestContext, req: &mut Request| {
            let body_len = req.take_body().into_bytes().len();
            async move {
                Response::ok().body(ResponseBody::Bytes(format!("got {body_len}").into_bytes()))
            }
        })
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]); // Client SETTINGS
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]); // ACK server SETTINGS

    // HEADERS: POST / (method=POST, scheme=http, path=/, authority=www.example.com)
    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block); // END_HEADERS, no END_STREAM

    // Send 80 KiB of body data in 16 KiB chunks
    let chunk = vec![0xABu8; 16_384];
    for i in 0..5 {
        let flags = u8::from(i == 4); // END_STREAM on last
        write_frame(&mut stream, 0x0, flags, 1, &chunk);
    }

    // Read response frames, collecting WINDOW_UPDATE increments
    let mut conn_window_increments: u32 = 0;
    let mut stream_window_increments: u32 = 0;
    let mut got_headers = false;
    let mut resp_body = Vec::new();
    let mut done = false;

    while !done {
        let (ftype, flags, sid, payload) = read_frame(&mut stream);
        match ftype {
            0x8 if payload.len() >= 4 => {
                // WINDOW_UPDATE
                let inc = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                    & 0x7FFF_FFFF;
                if sid == 0 {
                    conn_window_increments += inc;
                } else {
                    stream_window_increments += inc;
                }
            }
            0x1 => got_headers = true,
            0x0 => {
                // DATA
                resp_body.extend_from_slice(&payload);
                if flags & 0x1 != 0 {
                    done = true;
                }
            }
            _ => {}
        }
    }

    assert!(got_headers, "should receive response HEADERS");
    assert!(
        conn_window_increments > 0,
        "server should emit connection-level WINDOW_UPDATE for 80 KiB body"
    );
    assert!(
        stream_window_increments > 0,
        "server should emit stream-level WINDOW_UPDATE for 80 KiB body"
    );
    let body_str = String::from_utf8_lossy(&resp_body);
    assert!(
        body_str.contains("got 81920"),
        "response should echo body length, got: {body_str}"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Flow-control WINDOW_UPDATE test for the handler path.
#[test]
fn http2_handler_path_emits_window_updates_for_large_body() {
    let app = App::builder()
        .post("/", |_ctx: &RequestContext, req: &mut Request| {
            let body_len = req.take_body().into_bytes().len();
            async move {
                Response::ok().body(ResponseBody::Bytes(
                    format!("handler got {body_len}").into_bytes(),
                ))
            }
        })
        .build();

    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block);

    let chunk = vec![0xCDu8; 16_384];
    for i in 0..5 {
        let flags = u8::from(i == 4);
        write_frame(&mut stream, 0x0, flags, 1, &chunk);
    }

    let mut conn_window_increments: u32 = 0;
    let mut stream_window_increments: u32 = 0;
    let mut got_headers = false;
    let mut resp_body = Vec::new();
    let mut done = false;

    while !done {
        let (ftype, flags, sid, payload) = read_frame(&mut stream);
        match ftype {
            0x8 if payload.len() >= 4 => {
                let inc = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                    & 0x7FFF_FFFF;
                if sid == 0 {
                    conn_window_increments += inc;
                } else {
                    stream_window_increments += inc;
                }
            }
            0x1 => got_headers = true,
            0x0 => {
                resp_body.extend_from_slice(&payload);
                if flags & 0x1 != 0 {
                    done = true;
                }
            }
            _ => {}
        }
    }

    assert!(got_headers, "should receive response HEADERS");
    assert!(
        conn_window_increments > 0,
        "handler path: server should emit connection-level WINDOW_UPDATE"
    );
    assert!(
        stream_window_increments > 0,
        "handler path: server should emit stream-level WINDOW_UPDATE"
    );
    let body_str = String::from_utf8_lossy(&resp_body);
    assert!(
        body_str.contains("handler got 81920"),
        "handler response should echo body length, got: {body_str}"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Flow-control WINDOW_UPDATE test for the closure path.
/// The closure path has a fixed response, but the server still processes
/// incoming body data through flow control and emits WINDOW_UPDATEs.
#[test]
fn http2_closure_path_emits_window_updates_for_large_body() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block);

    let chunk = vec![0xEFu8; 16_384];
    for i in 0..5 {
        let flags = u8::from(i == 4);
        write_frame(&mut stream, 0x0, flags, 1, &chunk);
    }

    let mut conn_window_increments: u32 = 0;
    let mut stream_window_increments: u32 = 0;
    let mut got_headers = false;
    let mut resp_body = Vec::new();
    let mut done = false;

    while !done {
        let (ftype, flags, sid, payload) = read_frame(&mut stream);
        match ftype {
            0x8 if payload.len() >= 4 => {
                let inc = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                    & 0x7FFF_FFFF;
                if sid == 0 {
                    conn_window_increments += inc;
                } else {
                    stream_window_increments += inc;
                }
            }
            0x1 => got_headers = true,
            0x0 => {
                resp_body.extend_from_slice(&payload);
                if flags & 0x1 != 0 {
                    done = true;
                }
            }
            _ => {}
        }
    }

    assert!(got_headers, "should receive response HEADERS");
    assert!(
        conn_window_increments > 0,
        "closure path: server should emit connection-level WINDOW_UPDATE"
    );
    assert!(
        stream_window_increments > 0,
        "closure path: server should emit stream-level WINDOW_UPDATE"
    );
    assert_eq!(resp_body, b"closure-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

// -------------------------------------------------------------------
// Send-side flow control tests: verify the server respects the peer's
// receive window (set via SETTINGS_INITIAL_WINDOW_SIZE) and pauses
// DATA emission until the client sends WINDOW_UPDATE.
// -------------------------------------------------------------------

/// Helper: perform H2C handshake with a custom SETTINGS_INITIAL_WINDOW_SIZE.
fn h2_handshake_with_window(stream: &mut TcpStream, initial_window_size: u32) {
    stream.write_all(PREFACE).expect("write preface");
    // Client SETTINGS with INITIAL_WINDOW_SIZE (id=0x4).
    let mut settings_payload = [0u8; 6];
    settings_payload[0..2].copy_from_slice(&0x0004u16.to_be_bytes());
    settings_payload[2..6].copy_from_slice(&initial_window_size.to_be_bytes());
    write_frame(stream, 0x4, 0x0, 0, &settings_payload);

    read_settings_handshake(stream);
    // ACK server SETTINGS.
    write_frame(stream, 0x4, 0x1, 0, &[]);
}

/// Helper: perform H2C handshake with custom INITIAL_WINDOW_SIZE and
/// MAX_FRAME_SIZE settings.
fn h2_handshake_with_window_and_max_frame(
    stream: &mut TcpStream,
    initial_window_size: u32,
    max_frame_size: u32,
) {
    stream.write_all(PREFACE).expect("write preface");
    // Client SETTINGS with INITIAL_WINDOW_SIZE (id=0x4) and
    // MAX_FRAME_SIZE (id=0x5).
    let mut settings_payload = Vec::with_capacity(12);
    settings_payload.extend_from_slice(&0x0004u16.to_be_bytes());
    settings_payload.extend_from_slice(&initial_window_size.to_be_bytes());
    settings_payload.extend_from_slice(&0x0005u16.to_be_bytes());
    settings_payload.extend_from_slice(&max_frame_size.to_be_bytes());
    write_frame(stream, 0x4, 0x0, 0, &settings_payload);

    read_settings_handshake(stream);
    // ACK server SETTINGS.
    write_frame(stream, 0x4, 0x1, 0, &[]);
}

/// Helper: read DATA frames from the server on a given stream, sending
/// WINDOW_UPDATE for the stream after each DATA frame to unblock the server.
/// Returns the reassembled response body.
fn read_data_with_window_updates(stream: &mut TcpStream, stream_id: u32) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let (ty, flags, sid, payload) = read_frame(stream);
        match ty {
            0x0 if sid == stream_id => {
                // DATA frame.
                body.extend_from_slice(&payload);
                // Send WINDOW_UPDATE for stream so server can continue.
                if !payload.is_empty() {
                    let inc =
                        window_update_payload(u32::try_from(payload.len()).unwrap_or(u32::MAX));
                    write_frame(stream, 0x8, 0, stream_id, &inc);
                }
                if (flags & 0x1) != 0 {
                    break; // END_STREAM
                }
            }
            _ => {
                // Ignore other frames (e.g., WINDOW_UPDATE from server).
            }
        }
    }
    body
}

#[test]
fn http2_runtime_reactor_supports_slow_reader_through_response_write_boundary() {
    let expected: Vec<u8> = (0u8..=255).cycle().take(32_768).collect();
    let response_body = expected.clone();
    let app = App::builder()
        .get("/", move |_ctx: &RequestContext, _req: &mut Request| {
            let body = response_body.clone();
            async move { Response::ok().body(ResponseBody::Bytes(body)) }
        })
        .build();
    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");

    // One byte of stream credit forces the response writer to park after its
    // first DATA frame. Delaying all response reads exercises the reactor-backed
    // handshake and writer path with a slow client instead of a lockstep reader.
    h2_handshake_with_window(&mut stream, 1);
    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 1, &header_block);

    let response_headers = read_header_block(&mut stream, 1);
    assert!(!response_headers.is_empty(), "expected response HEADERS");

    let first_data = loop {
        let (ty, flags, sid, payload) = read_frame(&mut stream);
        if ty == 0x0 && sid == 1 {
            assert_eq!(payload.len(), 1, "tiny peer window must limit first DATA");
            assert_eq!(
                flags & 0x1,
                0,
                "response writer must remain parked before the final DATA"
            );
            break payload;
        }
    };

    // The one-byte DATA frame synchronizes with the response writer. Keep the
    // stream window exhausted long enough for a loaded worker to observe the
    // slow reader, then prove no additional frame was queued without credit.
    std::thread::sleep(Duration::from_millis(100));
    stream
        .set_nonblocking(true)
        .expect("set nonblocking for stalled-writer probe");
    let mut pending = [0u8; 1];
    let peek = stream.peek(&mut pending);
    stream
        .set_nonblocking(false)
        .expect("restore blocking mode after stalled-writer probe");
    assert!(
        matches!(peek, Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock),
        "server must not queue another frame while stream credit is exhausted: {peek:?}"
    );

    let remaining = u32::try_from(expected.len() - first_data.len()).expect("remaining body size");
    write_frame(&mut stream, 0x8, 0, 1, &window_update_payload(remaining));
    let mut actual = first_data;
    actual.extend_from_slice(&read_data_body(&mut stream, 1));
    assert_eq!(actual, expected);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_app_path_send_side_flow_control_small_window() {
    let body_data: Vec<u8> = (0u8..=255).cycle().take(32_768).collect();
    let expected = body_data.clone();
    let app = App::builder()
        .get("/", move |_ctx: &RequestContext, _req: &mut Request| {
            let body = body_data.clone();
            async move { Response::ok().body(ResponseBody::Bytes(body)) }
        })
        .build();
    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");

    // Handshake with small initial window (4096 bytes per stream).
    h2_handshake_with_window(&mut stream, 4096);

    // GET / on stream 1.
    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 1, &header_block);

    // Read response HEADERS.
    let _resp_headers = read_header_block(&mut stream, 1);

    // Read DATA with incremental WINDOW_UPDATE after each frame.
    let resp_body = read_data_with_window_updates(&mut stream, 1);
    assert_eq!(resp_body.len(), expected.len(), "body length mismatch");
    assert_eq!(resp_body, expected, "body content mismatch");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_handler_path_send_side_flow_control_small_window() {
    let body_data: Vec<u8> = (0u8..=255).cycle().take(32_768).collect();
    let expected = body_data.clone();
    let app = App::builder()
        .get("/", move |_ctx: &RequestContext, _req: &mut Request| {
            let body = body_data.clone();
            async move { Response::ok().body(ResponseBody::Bytes(body)) }
        })
        .build();
    let handler: Arc<dyn fastapi_core::Handler> = Arc::new(app);
    let (server, addr, server_thread) = spawn_server_handler(&handler);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");

    h2_handshake_with_window(&mut stream, 4096);

    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 1, &header_block);

    let _resp_headers = read_header_block(&mut stream, 1);
    let resp_body = read_data_with_window_updates(&mut stream, 1);
    assert_eq!(resp_body.len(), expected.len(), "body length mismatch");
    assert_eq!(resp_body, expected, "body content mismatch");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_closure_path_send_side_flow_control_small_window() {
    let (server, addr, server_thread) = spawn_server_closure();

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");

    h2_handshake_with_window(&mut stream, 4096);

    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 1, &header_block);

    let _resp_headers = read_header_block(&mut stream, 1);
    let resp_body = read_data_with_window_updates(&mut stream, 1);
    // Closure path returns fixed "closure-path-ok" (15 bytes) -- fits in 4096 window
    // so this validates the handshake works with custom SETTINGS_INITIAL_WINDOW_SIZE.
    assert_eq!(resp_body, b"closure-path-ok");

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

#[test]
fn http2_app_path_applies_reduced_peer_max_frame_size_during_send_wait() {
    let body_data: Vec<u8> = (0u8..=255).cycle().take(70_000).collect();
    let app = App::builder()
        .get("/", move |_ctx: &RequestContext, _req: &mut Request| {
            let body = body_data.clone();
            async move { Response::ok().body(ResponseBody::Bytes(body)) }
        })
        .build();
    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");

    // Start with a large peer max-frame-size and tiny stream window so the
    // server blocks in send-side flow control after the first byte.
    h2_handshake_with_window_and_max_frame(&mut stream, 1, 65_535);

    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 1, &header_block);
    let _resp_headers = read_header_block(&mut stream, 1);

    // First DATA frame must be 1 byte due to INITIAL_WINDOW_SIZE=1.
    let first_len = loop {
        let (ty, flags, sid, payload) = read_frame(&mut stream);
        if ty == 0x0 && sid == 1 {
            assert_eq!(payload.len(), 1, "expected first DATA to honor tiny window");
            assert_eq!(
                flags & 0x1,
                0,
                "response should not end after first byte for large body"
            );
            break payload.len();
        }
    };
    assert_eq!(first_len, 1);

    // While the server is stalled on flow control, lower MAX_FRAME_SIZE back to
    // RFC minimum (16384). Server should apply it before resuming DATA.
    let mut reduce_max = [0u8; 6];
    reduce_max[0..2].copy_from_slice(&0x0005u16.to_be_bytes());
    reduce_max[2..6].copy_from_slice(&16_384u32.to_be_bytes());
    write_frame(&mut stream, 0x4, 0x0, 0, &reduce_max);

    // Grant enough credit for this body and a second response on the connection.
    write_frame(&mut stream, 0x8, 0, 0, &window_update_payload(140_000));
    write_frame(&mut stream, 0x8, 0, 1, &window_update_payload(70_000));

    let mut saw_settings_ack = false;
    for stream_id in [1, 3] {
        let mut received = if stream_id == 1 { first_len } else { 0 };
        if stream_id == 3 {
            // Only WINDOW_UPDATE follows these HEADERS. This response must
            // inherit the frame limit acknowledged while stream 1 was stalled.
            write_frame(&mut stream, 0x1, 0x5, stream_id, &header_block);
            let _headers = read_header_block(&mut stream, stream_id);
            write_frame(
                &mut stream,
                0x8,
                0,
                stream_id,
                &window_update_payload(70_000),
            );
        }
        loop {
            let (ty, flags, sid, payload) = read_frame(&mut stream);
            if ty == 0x4 && sid == 0 && flags & 0x1 != 0 {
                saw_settings_ack = true;
            }
            if ty == 0x0 && sid == stream_id {
                assert!(
                    saw_settings_ack,
                    "expected SETTINGS ACK before DATA resumed"
                );
                assert!(
                    payload.len() <= 16_384,
                    "stream {stream_id} DATA exceeds the acknowledged frame limit"
                );
                received += payload.len();
                if flags & 0x1 != 0 {
                    break;
                }
            }
        }
        assert_eq!(received, 70_000, "incomplete stream {stream_id} response");
    }

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

// ---------- RFC 7540 frame validation E2E tests ----------

/// Server must reject PUSH_PROMISE frames (§6.6) -- app path.
#[test]
fn http2_app_path_rejects_push_promise() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // Send PUSH_PROMISE (frame type 0x5) on stream 1.
    write_frame(&mut stream, 0x5, 0x4, 1, &[0, 0, 0, 2, 0x82]);

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Server must reject DATA frames on stream 0 (§6.1) -- app path.
#[test]
fn http2_app_path_rejects_data_on_stream_zero() {
    let app = App::builder()
        .post(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // Send POST HEADERS without END_STREAM.
    let post_header_block: [u8; 17] = [
        0x83, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x4, 1, &post_header_block);

    // Send DATA on stream 0 -- protocol violation.
    write_frame(&mut stream, 0x0, 0x1, 0, b"bad");

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Server must reject GOAWAY with payload shorter than 8 bytes (§6.8).
#[test]
fn http2_app_path_rejects_short_goaway_payload() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // Send GOAWAY with only 4 bytes (should be >= 8).
    write_frame(&mut stream, 0x7, 0x0, 0, &[0, 0, 0, 0]);

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Server accepts well-formed GOAWAY and closes cleanly.
#[test]
fn http2_app_path_accepts_valid_goaway() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // Send valid GOAWAY: last_stream_id=0, error_code=0 (NO_ERROR).
    write_frame(&mut stream, 0x7, 0x0, 0, &[0, 0, 0, 0, 0, 0, 0, 0]);

    // Server should gracefully close.
    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// CONTINUATION bomb: sending many CONTINUATION frames that accumulate beyond
/// MAX_HEADER_BLOCK_SIZE (128 KiB) must close the connection with a protocol error.
#[test]
fn http2_app_path_rejects_continuation_bomb() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // Send HEADERS without END_HEADERS (flags = 0x1 = END_STREAM only).
    // Use a minimal valid HPACK fragment for :method=GET.
    let initial_header = [0x82u8]; // Indexed: :method=GET
    write_frame(&mut stream, 0x1, 0x1, 1, &initial_header);

    // Send CONTINUATION frames with 16 KiB padding each until we exceed 128 KiB.
    // 128 KiB / 16 KiB = 8 frames, so 9 frames should exceed the limit.
    let padding = vec![0u8; 16 * 1024];
    for _ in 0..9 {
        // CONTINUATION (0x9) without END_HEADERS (flags=0x0) on stream 1.
        write_frame(&mut stream, 0x9, 0x0, 1, &padding);
    }

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Verify the server's initial SETTINGS frame advertises MAX_CONCURRENT_STREAMS = 1.
#[test]
fn http2_server_settings_includes_max_concurrent_streams() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);

    // Read server SETTINGS (non-ACK) and check for MAX_CONCURRENT_STREAMS.
    let mut found_max_concurrent = false;
    for _ in 0..4 {
        let (ty, flags, _sid, payload) = read_frame(&mut stream);
        if ty == 0x4 && (flags & 0x1) == 0 {
            // Parse settings pairs (6 bytes each: u16 id + u32 value).
            for chunk in payload.as_chunks::<6>().0 {
                let id = u16::from_be_bytes([chunk[0], chunk[1]]);
                let value = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
                if id == 0x3 {
                    assert_eq!(value, 16, "advertise the default concurrent-stream limit");
                    found_max_concurrent = true;
                }
            }
            break;
        }
    }
    assert!(
        found_max_concurrent,
        "server SETTINGS must include MAX_CONCURRENT_STREAMS"
    );

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Server rejects HEADERS with even stream ID (only odd IDs are client-initiated).
#[test]
fn http2_app_path_rejects_even_stream_id() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    // Send HEADERS on stream 2 (even — protocol violation).
    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];
    write_frame(&mut stream, 0x1, 0x5, 2, &header_block);

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

/// Server rejects HEADERS with non-increasing stream ID.
#[test]
fn http2_app_path_rejects_non_increasing_stream_id() {
    let app = App::builder()
        .get(
            "/",
            |_ctx: &RequestContext, _req: &mut Request| async move {
                Response::ok().body(ResponseBody::Bytes(b"ok".to_vec()))
            },
        )
        .build();

    let (server, addr, server_thread) = spawn_server(app);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set write timeout");

    stream.write_all(PREFACE).expect("write preface");
    write_frame(&mut stream, 0x4, 0x0, 0, &[]);
    read_settings_handshake(&mut stream);
    write_frame(&mut stream, 0x4, 0x1, 0, &[]);

    let header_block: [u8; 17] = [
        0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90,
        0xf4, 0xff,
    ];

    // First request on stream 3 (valid).
    write_frame(&mut stream, 0x1, 0x5, 3, &header_block);

    // Consume response frames for stream 3 before sending the invalid one.
    let _resp = read_header_block(&mut stream, 3);
    let _body = read_data_body(&mut stream, 3);

    // Second request on stream 1 (lower than 3 — protocol violation).
    write_frame(&mut stream, 0x1, 0x5, 1, &header_block);

    assert_connection_closed(&mut stream);

    let _ = stream.shutdown(Shutdown::Both);
    server.shutdown();
    drop(TcpStream::connect(addr));
    server_thread.join().expect("server thread join");
}

mod request_header_admission {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Copy, Debug)]
    enum Dispatch {
        App,
        Handler,
        Closure,
    }

    fn admitted_response(request: &mut Request, calls: &AtomicUsize) -> Response {
        calls.fetch_add(1, Ordering::SeqCst);
        let body = ["host", "cookie", "accept", "content-length"]
            .map(|name| {
                let value = request.headers().get(name).unwrap_or(b"<absent>");
                format!("{name}={}", String::from_utf8_lossy(value))
            })
            .join("\n");
        Response::ok().body(ResponseBody::Bytes(body.into_bytes()))
    }

    fn spawn_admission_server(
        mode: Dispatch,
        calls: Arc<AtomicUsize>,
    ) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
        spawn_admission_server_with(mode, calls, admitted_response)
    }

    fn spawn_admission_server_with(
        mode: Dispatch,
        calls: Arc<AtomicUsize>,
        respond: fn(&mut Request, &AtomicUsize) -> Response,
    ) -> (Arc<TcpServer>, SocketAddr, std::thread::JoinHandle<()>) {
        // Exercise the explicit one-stream admission policy, independently of
        // the production default that now admits concurrent requests.
        let server = Arc::new(TcpServer::new(
            ServerConfig::new("127.0.0.1:0")
                .with_http2_max_concurrent_streams(1)
                .with_body_streaming_threshold(usize::MAX),
        ));
        let (addr_tx, addr_rx) = mpsc::channel();
        let server_thread = {
            let server = Arc::clone(&server);
            std::thread::spawn(move || {
                let runtime = http2_test_runtime();
                runtime.block_on(async move {
                    let cx = runtime_cx();
                    let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("bind admission server");
                    addr_tx.send(listener.local_addr().unwrap()).unwrap();
                    match mode {
                        Dispatch::App | Dispatch::Handler => {
                            let app = Arc::new(
                                App::builder()
                                    .get("/headers", move |_, request: &mut Request| {
                                        let response = respond(request, &calls);
                                        async move { response }
                                    })
                                    .build(),
                            );
                            match mode {
                                Dispatch::App => {
                                    let _ = server.serve_on_app(&cx, listener, app).await;
                                }
                                Dispatch::Handler => {
                                    let handler: Arc<dyn fastapi_core::Handler> = app;
                                    let _ = server.serve_on_handler(&cx, listener, handler).await;
                                }
                                Dispatch::Closure => unreachable!(),
                            }
                        }
                        Dispatch::Closure => {
                            let _ = server
                                .serve_on(&cx, listener, move |_, request: &mut Request| {
                                    let response = respond(request, &calls);
                                    async move { response }
                                })
                                .await;
                        }
                    }
                });
            })
        };
        let addr = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("admission server address");
        (server, addr, server_thread)
    }

    fn request_headers() -> fastapi_http::http2::HeaderList {
        [
            (b":method".as_slice(), b"GET".as_slice()),
            (b":scheme", b"http"),
            (b":path", b"/headers"),
            (b":authority", b"localhost"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_vec(), value.to_vec()))
        .collect()
    }

    fn connect_h2(addr: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(addr).expect("connect admission server");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream.write_all(PREFACE).unwrap();
        write_frame(&mut stream, 0x4, 0, 0, &[]);
        read_settings_handshake(&mut stream);
        write_frame(&mut stream, 0x4, 1, 0, &[]);
        stream
    }

    fn encode_headers(headers: &fastapi_http::http2::HeaderList) -> Vec<u8> {
        let mut block = Vec::new();
        for (name, value) in headers {
            fastapi_http::http2::hpack_encode_literal_without_indexing(&mut block, name, value);
        }
        block
    }

    fn send_headers(stream: &mut TcpStream, id: u32, headers: &fastapi_http::http2::HeaderList) {
        write_frame(stream, 0x1, 0x5, id, &encode_headers(headers));
    }

    #[derive(Clone, Copy, Debug)]
    enum BusyStream {
        ReceivingBody,
        SendingResponse,
    }

    fn exercise_overlapping_stream(addr: SocketAddr, calls: &AtomicUsize, busy: BusyStream) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sending = matches!(busy, BusyStream::SendingResponse);
        h2_handshake_with_window(&mut stream, if sending { 1 } else { 65_535 });

        let base = encode_headers(&request_headers());
        write_frame(&mut stream, 0x1, if sending { 0x5 } else { 0x4 }, 1, &base);
        let mut body = Vec::new();
        if sending {
            let _ = read_header_block(&mut stream, 1);
            let (ty, flags, sid, data) = read_frame(&mut stream);
            assert_eq!((ty, flags & 1, sid, data.len()), (0, 0, 1, 1));
            body = data;
        }

        // Index a new Accept field (static name index 19) on the refused
        // stream. The literal crosses the HEADERS/CONTINUATION boundary.
        let mut other = base.clone();
        other.extend_from_slice(&[0x53, 0x06, b'w', b'i']);
        write_frame(&mut stream, 0x1, 0, 3, &other);
        write_frame(&mut stream, 0x9, 0x4, 3, b"re-3");

        // Queue both halves of the refused body before observing its reset.
        // The second half is read after stream 1 completes. Both halves,
        // including the pad length and padding, consume connection credit.
        let mut data = vec![0; 16_384];
        write_frame(&mut stream, 0, 0, 3, &data);
        if sending {
            write_frame(&mut stream, 0x8, 0, 1, &window_update_payload(1024));
        } else {
            write_frame(&mut stream, 0, 0x1, 1, &[]);
        }
        data[0] = 3;
        write_frame(&mut stream, 0, 0x9, 3, &data);
        write_frame(&mut stream, 0x6, 0, 0, b"barrier!");

        let mut refused = false;
        let mut ended = false;
        let mut credit = 0;
        loop {
            let (ty, flags, sid, payload) = read_frame(&mut stream);
            match (ty, sid) {
                (0x3, 3) => {
                    assert!(!refused, "duplicate reset of refused stream");
                    assert_eq!(payload, rst_stream_payload(0x7));
                    refused = true;
                }
                (0x8, 0) => {
                    credit += u32::from_be_bytes(payload.try_into().unwrap());
                }
                (0x1, 1) if !sending => assert_eq!(flags & 0x5, 0x4),
                (0, 1) => {
                    assert!(!ended);
                    body.extend_from_slice(&payload);
                    ended = flags & 1 != 0;
                }
                (0x6, 0) => {
                    assert_eq!(flags & 1, 1);
                    assert_eq!(payload, b"barrier!");
                    break;
                }
                _ => panic!("unexpected frame {ty} on stream {sid} with {busy:?}"),
            }
        }
        assert!(
            refused && ended,
            "refused={refused}, ended={ended}, {busy:?}"
        );
        assert_eq!(credit, 32_768);
        assert_eq!(
            body,
            b"host=localhost\ncookie=<absent>\naccept=<absent>\ncontent-length=<absent>"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Dynamic index 62 is defined only on stream 3. Dispatch and the
        // returned header value prove both decoder synchronization and reuse.
        let mut next = base;
        next.push(0xbe);
        write_frame(&mut stream, 0x1, 0x5, 5, &next);
        if sending {
            write_frame(&mut stream, 0x8, 0, 5, &window_update_payload(1024));
        }
        let _ = read_header_block(&mut stream, 5);
        assert_eq!(
            read_data_body(&mut stream, 5),
            b"host=localhost\ncookie=<absent>\naccept=wire-3\ncontent-length=<absent>"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        stream.shutdown(Shutdown::Both).unwrap();
    }

    #[test]
    fn refused_peer_stream_preserves_connection_credit_and_compression_state() {
        for mode in [Dispatch::App, Dispatch::Handler, Dispatch::Closure] {
            for busy in [BusyStream::ReceivingBody, BusyStream::SendingResponse] {
                let calls = Arc::new(AtomicUsize::new(0));
                let (server, addr, thread) = spawn_admission_server(mode, Arc::clone(&calls));
                exercise_overlapping_stream(addr, &calls, busy);
                server.shutdown();
                drop(TcpStream::connect(addr));
                thread.join().expect("server join");
            }
        }
    }

    #[test]
    fn stream_response_credit_survives_request_upload_in_all_dispatch_modes() {
        let expected = b"host=localhost\ncookie=<absent>\naccept=<absent>\ncontent-length=<absent>";
        for mode in [Dispatch::App, Dispatch::Handler, Dispatch::Closure] {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn_admission_server(mode, Arc::clone(&calls));
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            h2_handshake_with_window(&mut stream, 8);

            let headers = encode_headers(&request_headers());
            write_frame(&mut stream, 0x1, 0x4, 1, &headers);
            write_frame(&mut stream, 0x8, 0, 1, &window_update_payload(5));

            // A concurrent request and its late credit must leave stream 1's
            // five extra bytes intact. Lower the initial size from 8 to 2.
            write_frame(&mut stream, 0x1, 0x5, 3, &headers);
            let (ty, _, sid, code) = read_frame(&mut stream);
            assert_eq!((ty, sid, code), (0x3, 3, rst_stream_payload(0x7).to_vec()));
            write_frame(&mut stream, 0x8, 0, 3, &window_update_payload(23));
            write_frame(&mut stream, 0x4, 0, 0, &[0, 4, 0, 0, 0, 2]);
            write_frame(&mut stream, 0, 1, 1, &[]);

            // PING marks all DATA the server can emit before more credit.
            // New stream 5 inherits the updated initial size alone.
            for (id, available) in [(1, 7), (5, 2)] {
                if id == 5 {
                    write_frame(&mut stream, 0x1, 0x5, id, &headers);
                }
                let _ = read_header_block(&mut stream, id);
                write_frame(&mut stream, 0x6, 0, 0, b"credit?!");
                let mut body = Vec::new();
                loop {
                    let (ty, flags, sid, payload) = read_frame(&mut stream);
                    if (ty, sid) == (0x6, 0) {
                        assert_eq!(flags & 1, 1);
                        assert_eq!(payload, b"credit?!");
                        break;
                    }
                    assert_eq!((ty, flags & 1, sid), (0, 0, id), "{mode:?}");
                    body.extend_from_slice(&payload);
                }
                assert_eq!(body, &expected[..available], "{mode:?} stream {id}");
                write_frame(&mut stream, 0x8, 0, id, &window_update_payload(1024));
                body.extend(read_data_body(&mut stream, id));
                assert_eq!(body, expected, "{mode:?} stream {id}");
            }
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            stream.shutdown(Shutdown::Both).unwrap();
            server.shutdown();
            drop(TcpStream::connect(addr));
            thread.join().expect("server join");
        }
    }

    #[test]
    fn upload_trailers_end_the_body_and_preserve_hpack_state() {
        fn echo(request: &mut Request, calls: &AtomicUsize) -> Response {
            calls.fetch_add(1, Ordering::SeqCst);
            let mut out = request.headers().get("x-proof").unwrap().to_vec();
            out.push(b'\n');
            if let Some(trailers) = request.trailers() {
                for proof in trailers.get_all("x-proof") {
                    out.extend_from_slice(proof);
                    out.push(b'\n');
                }
            }
            out.extend(request.take_body().into_bytes());
            Response::ok().body(ResponseBody::Bytes(out))
        }

        for mode in [Dispatch::App, Dispatch::Handler, Dispatch::Closure] {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) =
                spawn_admission_server_with(mode, Arc::clone(&calls), echo);
            let mut stream = connect_h2(addr);
            let base = encode_headers(&request_headers());
            let mut headers = base.clone();
            for (name, value) in [
                (b"x-proof".as_slice(), b"head".as_slice()),
                (b"content-length", b"6"),
            ] {
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut headers,
                    name,
                    value,
                );
            }
            write_frame(&mut stream, 0x1, 0x4, 1, &headers);
            write_frame(&mut stream, 0, 0x8, 1, b"\x02abc\x00\x00");
            write_frame(&mut stream, 0, 0, 1, b"def");

            // Literal with incremental indexing. END_STREAM belongs to the
            // first HEADERS, while END_HEADERS follows the rest of its value.
            write_frame(&mut stream, 0x1, 0x1, 1, b"\x40\x07x-proof\x07tr");
            let mut tail = b"ailer".to_vec();
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut tail, b"x-proof", b"second",
            );
            write_frame(&mut stream, 0x9, 0x4, 1, &tail);
            let _ = read_header_block(&mut stream, 1);
            assert_eq!(read_data_body(&mut stream, 1), b"head\ntrailer\nsecond\nabcdef", "{mode:?}");

            // Index 62 resolves only if the preceding trailers were decoded.
            let mut next = base;
            next.push(0xbe);
            write_frame(&mut stream, 0x1, 0x5, 3, &next);
            let _ = read_header_block(&mut stream, 3);
            assert_eq!(read_data_body(&mut stream, 3), b"trailer\n", "{mode:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            stream.shutdown(Shutdown::Both).unwrap();
            server.shutdown();
            drop(TcpStream::connect(addr));
            thread.join().expect("server join");
        }
    }

    #[test]
    fn invalid_request_trailers_never_dispatch() {
        let cases = [
            ("missing END_STREAM", 0x4, "3", "x-proof", "ok"),
            ("pseudo-header", 0x5, "3", ":path", "/changed"),
            ("framing field", 0x5, "3", "content-length", "3"),
            ("incomplete body", 0x5, "4", "x-proof", "ok"),
        ];
        for mode in [Dispatch::App, Dispatch::Handler, Dispatch::Closure] {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, thread) = spawn_admission_server(mode, Arc::clone(&calls));
            for (case, flags, length, name, value) in cases {
                let calls_before = calls.load(Ordering::SeqCst);
                let mut stream = connect_h2(addr);
                let mut headers = request_headers();
                headers.push((b"content-length".to_vec(), length.as_bytes().to_vec()));
                write_frame(&mut stream, 0x1, 0x4, 1, &encode_headers(&headers));
                write_frame(&mut stream, 0, 0, 1, b"abc");
                let mut trailers = Vec::new();
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut trailers,
                    name.as_bytes(),
                    value.as_bytes(),
                );
                write_frame(&mut stream, 0x1, flags, 1, &trailers);
                assert_eq!(
                    read_frame(&mut stream),
                    (0x3, 0, 1, rst_stream_payload(0x1).to_vec()),
                    "{mode:?}: {case} must reset only its stream"
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    calls_before,
                    "{mode:?}: {case}"
                );
                send_headers(&mut stream, 3, &request_headers());
                let fields = fastapi_http::http2::HpackDecoder::new()
                    .decode(&read_header_block(&mut stream, 3))
                    .unwrap();
                assert!(fields.contains(&(b":status".to_vec(), b"200".to_vec())));
                assert_eq!(
                    read_data_body(&mut stream, 3),
                    b"host=localhost\ncookie=<absent>\naccept=<absent>\ncontent-length=<absent>"
                );
                assert_eq!(calls.load(Ordering::SeqCst), calls_before + 1);
                stream.shutdown(Shutdown::Both).unwrap();
            }
            server.shutdown();
            drop(TcpStream::connect(addr));
            thread.join().expect("server join");
        }
    }

    #[test]
    fn malformed_heads_never_dispatch_in_any_server_mode() {
        let mut cases = Vec::new();
        let mut headers = request_headers();
        headers.remove(1);
        cases.push(("missing scheme", headers));
        let mut headers = request_headers();
        headers.push((b":scheme".to_vec(), b"https".to_vec()));
        cases.push(("duplicate scheme", headers));
        for (name, value, label) in [
            (
                b"x-Upper".as_slice(),
                b"value".as_slice(),
                "uppercase field",
            ),
            (b"connection", b"keep-alive", "connection field"),
            (
                b"x-field",
                b"value\r\ninjected: true",
                "injected field value",
            ),
            (b"te", b"gzip", "invalid TE"),
            (b"host", b"attacker.example", "conflicting authority"),
            (b"content-length", b"0, 1", "conflicting lengths"),
            (b"content-length", b"+0", "signed length"),
        ] {
            let mut headers = request_headers();
            headers.push((name.to_vec(), value.to_vec()));
            cases.push((label, headers));
        }
        let mut headers = request_headers();
        headers[3].1 = b"user@localhost".to_vec();
        cases.push(("userinfo authority", headers));
        cases.push((
            "unsupported CONNECT",
            vec![
                (b":method".to_vec(), b"CONNECT".to_vec()),
                (b":authority".to_vec(), b"localhost:443".to_vec()),
            ],
        ));

        for mode in [Dispatch::App, Dispatch::Handler, Dispatch::Closure] {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, server_thread) = spawn_admission_server(mode, Arc::clone(&calls));
            for (label, headers) in &cases {
                let calls_before = calls.load(Ordering::SeqCst);
                let mut stream = connect_h2(addr);
                send_headers(&mut stream, 1, headers);
                assert_eq!(
                    read_frame(&mut stream),
                    (0x3, 0, 1, rst_stream_payload(0x1).to_vec()),
                    "{mode:?}: {label} must reset only its stream"
                );
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    calls_before,
                    "{mode:?}: {label} reached application"
                );
                send_headers(&mut stream, 3, &request_headers());
                let fields = fastapi_http::http2::HpackDecoder::new()
                    .decode(&read_header_block(&mut stream, 3))
                    .unwrap();
                assert!(fields.contains(&(b":status".to_vec(), b"200".to_vec())));
                assert!(
                    String::from_utf8_lossy(&read_data_body(&mut stream, 3))
                        .contains("host=localhost")
                );
                assert_eq!(calls.load(Ordering::SeqCst), calls_before + 1);
                stream.shutdown(Shutdown::Both).unwrap();
            }

            // Rejecting malformed clients must not stop healthy connections.
            let mut stream = connect_h2(addr);
            send_headers(&mut stream, 1, &request_headers());
            let block = read_header_block(&mut stream, 1);
            let fields = fastapi_http::http2::HpackDecoder::new()
                .decode(&block)
                .unwrap();
            assert!(
                fields.contains(&(b":status".to_vec(), b"200".to_vec())),
                "{mode:?}"
            );
            assert!(
                String::from_utf8_lossy(&read_data_body(&mut stream, 1)).contains("host=localhost")
            );
            assert_eq!(calls.load(Ordering::SeqCst), cases.len() + 1);
            stream.shutdown(Shutdown::Both).unwrap();
            server.shutdown();
            drop(TcpStream::connect(addr));
            server_thread.join().expect("admission server join");
        }
    }

    #[test]
    fn valid_repeated_fields_reach_all_dispatch_modes_without_data_loss() {
        for mode in [Dispatch::App, Dispatch::Handler, Dispatch::Closure] {
            let calls = Arc::new(AtomicUsize::new(0));
            let (server, addr, server_thread) = spawn_admission_server(mode, Arc::clone(&calls));
            let mut stream = connect_h2(addr);
            for (id, authority, host, expected_host) in [
                (1, Some("LOCALHOST:80"), "localhost", "LOCALHOST:80"),
                (3, None, "localhost", "localhost"),
                (5, Some("[::1]:80"), "[0:0:0:0:0:0:0:1]", "[::1]:80"),
            ] {
                let mut headers = request_headers();
                if let Some(authority) = authority {
                    headers[3].1 = authority.as_bytes().to_vec();
                } else {
                    headers.pop();
                }
                for (name, value) in [
                    ("host", host),
                    ("cookie", "session=first"),
                    ("accept", "application/json"),
                    ("cookie", "csrf=second"),
                    ("accept", "text/plain"),
                    ("content-length", "000, 0"),
                    ("content-length", "0"),
                    ("te", "Trailers"),
                ] {
                    headers.push((name.as_bytes().to_vec(), value.as_bytes().to_vec()));
                }
                send_headers(&mut stream, id, &headers);
                let block = read_header_block(&mut stream, id);
                let fields = fastapi_http::http2::HpackDecoder::new()
                    .decode(&block)
                    .unwrap();
                assert!(
                    fields.contains(&(b":status".to_vec(), b"200".to_vec())),
                    "{mode:?}"
                );
                let body = read_data_body(&mut stream, id);
                assert_eq!(
                    String::from_utf8_lossy(&body),
                    format!(
                        "host={expected_host}\ncookie=session=first; csrf=second\naccept=application/json, text/plain\ncontent-length=0"
                    ),
                    "{mode:?}"
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            stream.shutdown(Shutdown::Both).unwrap();
            server.shutdown();
            drop(TcpStream::connect(addr));
            server_thread.join().expect("admission server join");
        }
    }
}

mod pending_peer_controls {
    use super::*;
    use asupersync::stream::Stream;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    #[derive(Clone, Copy)]
    enum SuspendAt {
        Handler,
        Body,
    }

    struct Probe {
        stage: SuspendAt,
        ready: AtomicBool,
        waker: Mutex<Option<Waker>>,
        entered: mpsc::Sender<()>,
        cleaned: mpsc::Sender<()>,
        events: Mutex<Vec<&'static str>>,
        work_drops: AtomicUsize,
        background_drops: AtomicUsize,
        cleanups: AtomicUsize,
    }

    impl Probe {
        fn release(&self) {
            self.ready.store(true, Ordering::SeqCst);
            if let Some(waker) = self.waker.lock().expect("work waker").take() {
                waker.wake();
            }
        }

        fn event(&self, event: &'static str) {
            self.events.lock().expect("events").push(event);
        }
    }

    struct PendingWork {
        probe: Arc<Probe>,
        entered: bool,
    }

    impl PendingWork {
        fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
            if !self.entered {
                self.entered = true;
                self.probe.event("work_poll");
                self.probe.entered.send(()).expect("report pending work");
            }
            *self.probe.waker.lock().expect("work waker") = Some(cx.waker().clone());
            if self.probe.ready.load(Ordering::SeqCst) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }

    impl Drop for PendingWork {
        fn drop(&mut self) {
            assert_eq!(self.probe.cleanups.load(Ordering::SeqCst), 0);
            assert_eq!(self.probe.work_drops.fetch_add(1, Ordering::SeqCst), 0);
            self.probe.event("work_drop");
        }
    }

    struct PendingHandler(PendingWork);

    impl Future for PendingHandler {
        type Output = Response;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            match self.0.poll(cx) {
                Poll::Ready(()) => {
                    Poll::Ready(Response::ok().body(ResponseBody::Bytes(b"resumed".to_vec())))
                }
                Poll::Pending => Poll::Pending,
            }
        }
    }

    struct PendingBody {
        work: PendingWork,
        yielded: bool,
    }

    impl Stream for PendingBody {
        type Item = Vec<u8>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.yielded {
                return Poll::Ready(None);
            }
            match self.work.poll(cx) {
                Poll::Ready(()) => {
                    self.yielded = true;
                    Poll::Ready(Some(b"resumed".to_vec()))
                }
                Poll::Pending => Poll::Pending,
            }
        }
    }

    struct QueuedBackground(Arc<Probe>);

    impl Future for QueuedBackground {
        type Output = ();

        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            assert_eq!(self.0.cleanups.load(Ordering::SeqCst), 0);
            self.0.event("background");
            Poll::Ready(())
        }
    }

    impl Drop for QueuedBackground {
        fn drop(&mut self) {
            assert_eq!(self.0.cleanups.load(Ordering::SeqCst), 0);
            assert_eq!(self.0.background_drops.fetch_add(1, Ordering::SeqCst), 0);
            self.0.event("background_drop");
        }
    }

    fn response(
        ctx: &RequestContext,
        req: &mut Request,
        probe: Arc<Probe>,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        if req.path() == "/next" {
            probe.event("next");
            let mut body = b"next:".to_vec();
            body.extend_from_slice(req.headers().get("x-dynamic").unwrap_or(b"missing"));
            return Box::pin(std::future::ready(
                Response::ok().body(ResponseBody::Bytes(body)),
            ));
        }
        let cleanup_probe = Arc::clone(&probe);
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                assert_eq!(cleanup_probe.work_drops.load(Ordering::SeqCst), 1);
                assert_eq!(cleanup_probe.background_drops.load(Ordering::SeqCst), 1);
                assert_eq!(cleanup_probe.cleanups.fetch_add(1, Ordering::SeqCst), 0);
                cleanup_probe.event("cleanup");
                cleanup_probe.cleaned.send(()).expect("report cleanup");
            })
        }));
        let tasks = fastapi_core::BackgroundTasks::new();
        tasks.add_async(QueuedBackground(Arc::clone(&probe)));
        req.insert_extension(tasks);
        let work = PendingWork {
            probe: Arc::clone(&probe),
            entered: false,
        };
        match probe.stage {
            SuspendAt::Handler => Box::pin(PendingHandler(work)),
            SuspendAt::Body => Box::pin(std::future::ready(Response::ok().body(
                ResponseBody::stream(PendingBody {
                    work,
                    yielded: false,
                }),
            ))),
        }
    }

    struct Fixture {
        server: Arc<TcpServer>,
        addr: SocketAddr,
        thread: std::thread::JoinHandle<()>,
        probe: Arc<Probe>,
        entered: mpsc::Receiver<()>,
        cleaned: mpsc::Receiver<()>,
    }

    impl Fixture {
        fn spawn(mode: u8, stage: SuspendAt) -> Self {
            let (entered_tx, entered) = mpsc::channel();
            let (cleaned_tx, cleaned) = mpsc::channel();
            let probe = Arc::new(Probe {
                stage,
                ready: AtomicBool::new(false),
                waker: Mutex::new(None),
                entered: entered_tx,
                cleaned: cleaned_tx,
                events: Mutex::new(Vec::new()),
                work_drops: AtomicUsize::new(0),
                background_drops: AtomicUsize::new(0),
                cleanups: AtomicUsize::new(0),
            });
            let handler_probe = Arc::clone(&probe);
            let (server, addr, thread) = if mode < 2 {
                let next_probe = Arc::clone(&probe);
                let app = App::builder()
                    .get(
                        "/blocked",
                        move |ctx: &RequestContext, req: &mut Request| {
                            response(ctx, req, Arc::clone(&handler_probe))
                        },
                    )
                    .get("/next", move |ctx: &RequestContext, req: &mut Request| {
                        response(ctx, req, Arc::clone(&next_probe))
                    })
                    .build();
                if mode == 0 {
                    spawn_server_with_config(
                        app,
                        ServerConfig::new("127.0.0.1:0").with_http2_max_concurrent_streams(1),
                    )
                } else {
                    spawn_server_handler_with_config(
                        &(Arc::new(app) as Arc<dyn fastapi_core::Handler>),
                        ServerConfig::new("127.0.0.1:0").with_http2_max_concurrent_streams(1),
                    )
                }
            } else {
                let server = Arc::new(TcpServer::new(
                    ServerConfig::new("127.0.0.1:0").with_http2_max_concurrent_streams(1),
                ));
                let thread_server = Arc::clone(&server);
                let (addr_tx, addr_rx) = mpsc::channel();
                let thread = std::thread::spawn(move || {
                    let runtime = http2_test_runtime();
                    runtime.block_on(async move {
                        let cx = runtime_cx();
                        let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                            .await
                            .expect("bind");
                        addr_tx
                            .send(listener.local_addr().expect("address"))
                            .expect("send address");
                        let result = thread_server
                            .serve_on(&cx, listener, move |ctx, req| {
                                response(&ctx, req, Arc::clone(&handler_probe))
                            })
                            .await;
                        assert!(
                            matches!(result, Err(fastapi_http::ServerError::Shutdown)),
                            "explicit drain must return Shutdown: {result:?}"
                        );
                    });
                });
                let addr = addr_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("address");
                (server, addr, thread)
            };
            Self {
                server,
                addr,
                thread,
                probe,
                entered,
                cleaned,
            }
        }

        fn begin(&self) -> TcpStream {
            let mut client = TcpStream::connect(self.addr).expect("connect");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .expect("write timeout");
            client.write_all(PREFACE).expect("preface");
            write_frame(&mut client, 0x4, 0, 0, &[]);
            read_settings_handshake(&mut client);
            write_frame(&mut client, 0x4, 1, 0, &[]);
            write_frame(&mut client, 0x1, 0x5, 1, &headers("/blocked"));
            if matches!(self.probe.stage, SuspendAt::Body) {
                assert_response_head(&mut client, 1);
            }
            self.entered
                .recv_timeout(Duration::from_secs(5))
                .expect("handler or body must be polled and suspended");
            assert_eq!(*self.probe.events.lock().expect("events"), ["work_poll"]);
            client
        }

        fn await_cleanup(&self) {
            self.cleaned
                .recv_timeout(Duration::from_secs(5))
                .expect("cleanup must finish without waiting for the request deadline");
            assert_eq!(self.probe.work_drops.load(Ordering::SeqCst), 1);
            assert_eq!(self.probe.background_drops.load(Ordering::SeqCst), 1);
            assert_eq!(self.probe.cleanups.load(Ordering::SeqCst), 1);
        }

        fn stop(self, client: TcpStream) {
            client.shutdown(Shutdown::Both).expect("close client");
            self.server.shutdown();
            drop(TcpStream::connect(self.addr));
            self.thread.join().expect("join pending-work server");
        }
    }

    fn headers(path: &str) -> Vec<u8> {
        let mut headers = Vec::new();
        for (name, value) in [
            (":method", "GET"),
            (":scheme", "http"),
            (":path", path),
            (":authority", "localhost"),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut headers,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        headers
    }

    fn assert_response_head(client: &mut TcpStream, expected_stream: u32) {
        let (kind, flags, id, block) = read_frame(client);
        assert_eq!((kind, flags, id), (0x1, 0x4, expected_stream));
        let decoded = fastapi_http::http2::HpackDecoder::new()
            .decode(&block)
            .expect("response headers");
        assert!(decoded.contains(&(b":status".to_vec(), b"200".to_vec())));
    }

    fn assert_response(client: &mut TcpStream, id: u32, expected: &[u8]) {
        assert_response_head(client, id);
        let mut body = Vec::new();
        loop {
            let (kind, flags, stream_id, payload) = read_frame(client);
            assert_eq!((kind, stream_id), (0x0, id));
            body.extend_from_slice(&payload);
            if flags & 0x1 != 0 {
                break;
            }
        }
        assert_eq!(body, expected);
    }

    fn assert_ping(client: &mut TcpStream, payload: &[u8]) {
        let (kind, flags, id, reply) = read_frame(client);
        assert_eq!((kind, flags, id), (0x6, 0x1, 0));
        assert_eq!(reply, payload);
    }

    fn reset_pending(stage: SuspendAt) {
        for mode in 0..3 {
            let fixture = Fixture::spawn(mode, stage);
            let mut client = fixture.begin();
            // No response DATA has been produced and the default send window
            // still has all its credit. Cancellation must not depend on a
            // producer completing or the flow-control window becoming empty.
            write_frame(&mut client, 0x3, 0, 1, &rst_stream_payload(0x8));
            fixture.await_cleanup();
            assert_eq!(
                *fixture.probe.events.lock().expect("events"),
                ["work_poll", "work_drop", "background_drop", "cleanup"],
                "mode {mode}: abandoned work drops before cleanup without running background work"
            );

            write_frame(&mut client, 0x6, 0, 0, b"reusable");
            assert_ping(&mut client, b"reusable");
            write_frame(&mut client, 0x1, 0x5, 3, &headers("/next"));
            assert_response(&mut client, 3, b"next:missing");
            assert_eq!(
                *fixture.probe.events.lock().expect("events"),
                [
                    "work_poll",
                    "work_drop",
                    "background_drop",
                    "cleanup",
                    "next"
                ]
            );
            fixture.stop(client);
        }
    }

    #[test]
    fn peer_reset_cancels_pending_handlers_and_reuses_every_dispatch_mode() {
        reset_pending(SuspendAt::Handler);
    }

    #[test]
    fn peer_reset_cancels_pending_body_producers_and_reuses_every_dispatch_mode() {
        reset_pending(SuspendAt::Body);
    }

    #[test]
    fn ping_is_acknowledged_while_a_handler_is_pending_without_cancelling_it() {
        for mode in 0..3 {
            let fixture = Fixture::spawn(mode, SuspendAt::Handler);
            let mut client = fixture.begin();
            write_frame(&mut client, 0x6, 0, 0, b"working!");
            assert_ping(&mut client, b"working!");
            assert!(!fixture.probe.ready.load(Ordering::SeqCst));
            assert_eq!(*fixture.probe.events.lock().expect("events"), ["work_poll"]);
            fixture.probe.release();
            assert_response(&mut client, 1, b"resumed");
            fixture.await_cleanup();
            assert_eq!(
                *fixture.probe.events.lock().expect("events"),
                [
                    "work_poll",
                    "work_drop",
                    "background",
                    "background_drop",
                    "cleanup"
                ]
            );
            fixture.stop(client);
        }
    }

    #[test]
    fn partial_peer_frame_survives_handler_completion_and_connection_reuse() {
        for mode in 0..3 {
            // Split once inside the frame header and once inside its payload.
            for split in [4, 12] {
                let fixture = Fixture::spawn(mode, SuspendAt::Handler);
                let mut client = fixture.begin();
                let ping = [
                    0, 0, 8, 0x6, 0, 0, 0, 0, 0, b'p', b'a', b'r', b't', b'i', b'a', b'l', b'!',
                ];
                client.write_all(&ping[..split]).expect("partial PING");
                fixture.probe.release();
                // An incomplete incoming frame must not hold a ready response
                // hostage. Bytes consumed before readiness remain owned by the
                // connection; the next read must continue the same frame.
                assert_response(&mut client, 1, b"resumed");
                fixture.await_cleanup();
                client.write_all(&ping[split..]).expect("complete PING");
                assert_ping(&mut client, b"partial!");
                write_frame(&mut client, 0x1, 0x5, 3, &headers("/next"));
                assert_response(&mut client, 3, b"next:missing");
                fixture.stop(client);
            }
        }
    }

    #[test]
    fn refused_fragmented_headers_update_hpack_while_a_handler_is_pending() {
        for mode in 0..3 {
            let fixture = Fixture::spawn(mode, SuspendAt::Handler);
            let mut client = fixture.begin();
            let mut refused = headers("/next");
            refused.extend_from_slice(&[0x40, 9]);
            refused.extend_from_slice(b"x-dynamic");
            refused.push(8);
            refused.extend_from_slice(b"retained");
            let split = refused.len() - 5;
            write_frame(&mut client, 0x1, 0x1, 3, &refused[..split]);
            write_frame(&mut client, 0x9, 0x4, 3, &refused[split..]);
            let (kind, flags, id, code) = read_frame(&mut client);
            assert_eq!((kind, flags, id), (0x3, 0, 3));
            assert_eq!(code, rst_stream_payload(0x7));
            assert_eq!(*fixture.probe.events.lock().expect("events"), ["work_poll"]);

            fixture.probe.release();
            assert_response(&mut client, 1, b"resumed");
            fixture.await_cleanup();
            let mut next = headers("/next");
            next.push(0xbe); // Dynamic index 62 introduced by the refused stream.
            write_frame(&mut client, 0x1, 0x5, 5, &next);
            assert_response(&mut client, 5, b"next:retained");
            assert_eq!(
                *fixture.probe.events.lock().expect("events"),
                [
                    "work_poll",
                    "work_drop",
                    "background",
                    "background_drop",
                    "cleanup",
                    "next"
                ]
            );
            fixture.stop(client);
        }
    }
}

mod blocked_response_writes {
    use super::*;
    use asupersync::stream::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    // Exceeds ordinary TCP send/receive buffers. One producer chunk remains
    // active while the client deliberately stops reading the response.
    const RESPONSE_BYTES: usize = 32 * 1024 * 1024;
    const FLOW_CREDIT: u32 = 128 * 1024 * 1024;

    #[derive(Clone, Copy, Debug)]
    enum BlockAt {
        Headers,
        Data,
    }

    struct Probe {
        stage: BlockAt,
        polls: AtomicUsize,
        drops: AtomicUsize,
        cleanups: AtomicUsize,
        background: AtomicBool,
        cleaned: mpsc::Sender<()>,
    }

    struct ResponseProducer {
        bytes: Option<Vec<u8>>,
        probe: Arc<Probe>,
    }

    impl Stream for ResponseProducer {
        type Item = Vec<u8>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.probe.polls.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(self.bytes.take())
        }
    }

    impl Drop for ResponseProducer {
        fn drop(&mut self) {
            assert_eq!(self.probe.cleanups.load(Ordering::SeqCst), 0);
            assert_eq!(self.probe.drops.fetch_add(1, Ordering::SeqCst), 0);
        }
    }

    fn response(ctx: &RequestContext, req: &mut Request, probe: Arc<Probe>) -> Response {
        if req.path() == "/next" {
            return Response::ok().body(ResponseBody::Bytes(
                req.headers().get("x-proof").unwrap_or(b"missing").to_vec(),
            ));
        }
        let cleanup = Arc::clone(&probe);
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                assert_eq!(
                    cleanup.drops.load(Ordering::SeqCst),
                    1,
                    "producer drops before cleanup"
                );
                assert_eq!(cleanup.cleanups.fetch_add(1, Ordering::SeqCst), 0);
                cleanup.cleaned.send(()).expect("report cleanup");
            })
        }));
        let background = Arc::clone(&probe);
        let tasks = fastapi_core::BackgroundTasks::new();
        tasks.add(move || {
            background.background.store(true, Ordering::SeqCst);
        });
        req.insert_extension(tasks);
        let (response, bytes) = match probe.stage {
            BlockAt::Headers => (
                Response::ok().header("x-large", vec![b'h'; RESPONSE_BYTES]),
                b"must remain unpolled".to_vec(),
            ),
            BlockAt::Data => (Response::ok(), vec![0xa5; RESPONSE_BYTES]),
        };
        response.body(ResponseBody::stream(ResponseProducer {
            bytes: Some(bytes),
            probe,
        }))
    }

    struct Fixture {
        server: Arc<TcpServer>,
        addr: SocketAddr,
        thread: Option<std::thread::JoinHandle<()>>,
        probe: Arc<Probe>,
        cleaned: mpsc::Receiver<()>,
    }

    impl Fixture {
        fn spawn(mode: u8, stage: BlockAt, read_timeout: Duration) -> Self {
            Self::spawn_with_write_timeout(mode, stage, read_timeout, Duration::from_secs(30))
        }

        fn spawn_with_write_timeout(
            mode: u8,
            stage: BlockAt,
            read_timeout: Duration,
            write_timeout: Duration,
        ) -> Self {
            let (cleaned_tx, cleaned) = mpsc::channel();
            let probe = Arc::new(Probe {
                stage,
                polls: AtomicUsize::new(0),
                drops: AtomicUsize::new(0),
                cleanups: AtomicUsize::new(0),
                background: AtomicBool::new(false),
                cleaned: cleaned_tx,
            });
            let server = Arc::new(TcpServer::new(
                ServerConfig::new("127.0.0.1:0")
                    .with_request_read_timeout(read_timeout)
                    .with_response_write_timeout(write_timeout)
                    .with_http2_max_concurrent_streams(1)
                    .with_drain_timeout(Duration::from_millis(200)),
            ));
            let thread_server = Arc::clone(&server);
            let handler_probe = Arc::clone(&probe);
            let (addr_tx, addr_rx) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                let runtime = http2_test_runtime();
                runtime.block_on(async move {
                    let cx = runtime_cx();
                    let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("bind");
                    addr_tx.send(listener.local_addr().unwrap()).unwrap();
                    if mode < 2 {
                        let next_probe = Arc::clone(&handler_probe);
                        let app = Arc::new(
                            App::builder()
                                .get(
                                    "/blocked",
                                    move |ctx: &RequestContext, req: &mut Request| {
                                        std::future::ready(response(
                                            ctx,
                                            req,
                                            Arc::clone(&handler_probe),
                                        ))
                                    },
                                )
                                .get("/next", move |ctx: &RequestContext, req: &mut Request| {
                                    std::future::ready(response(ctx, req, Arc::clone(&next_probe)))
                                })
                                .build(),
                        );
                        if mode == 0 {
                            let _ = thread_server.serve_on_app(&cx, listener, app).await;
                        } else {
                            let _ = thread_server.serve_on_handler(&cx, listener, app).await;
                        }
                    } else {
                        let _ = thread_server
                            .serve_on(&cx, listener, move |ctx, req| {
                                std::future::ready(response(&ctx, req, Arc::clone(&handler_probe)))
                            })
                            .await;
                    }
                });
            });
            Self {
                server,
                addr: addr_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("server address"),
                thread: Some(thread),
                probe,
                cleaned,
            }
        }

        fn begin(&self) -> (TcpStream, Vec<u8>) {
            let mut client = TcpStream::connect(self.addr).expect("connect");
            client
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            h2_handshake_with_window(&mut client, FLOW_CREDIT);
            write_frame(&mut client, 8, 0, 0, &window_update_payload(FLOW_CREDIT));
            write_frame(&mut client, 1, 5, 1, &headers("/blocked"));
            let (kind, flags, id, block) = read_frame(&mut client);
            assert_eq!((kind, id), (1, 1));
            match self.probe.stage {
                BlockAt::Headers => assert_eq!(flags, 0, "header section must still be in flight"),
                BlockAt::Data => {
                    assert_eq!(flags, 4);
                    let (kind, flags, id, bytes) = read_frame(&mut client);
                    assert_eq!((kind, flags, id), (0, 0, 1));
                    assert_eq!(bytes, vec![0xa5; 16_384]);
                }
            }
            (client, block)
        }

        fn await_cleanup(&self) {
            self.cleaned.recv_timeout(Duration::from_secs(5)).expect(
                "blocked socket write must release resources before the client resumes reading",
            );
            assert_eq!(self.probe.drops.load(Ordering::SeqCst), 1);
            assert_eq!(self.probe.cleanups.load(Ordering::SeqCst), 1);
            assert!(!self.probe.background.load(Ordering::SeqCst));
            assert_eq!(
                self.probe.polls.load(Ordering::SeqCst),
                match self.probe.stage {
                    BlockAt::Headers => 0,
                    BlockAt::Data => 1,
                }
            );
        }

        fn stop(mut self, client: TcpStream) {
            let _ = client.shutdown(Shutdown::Both);
            self.server.shutdown();
            self.thread.take().unwrap().join().expect("server join");
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.shutdown();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn headers(path: &str) -> Vec<u8> {
        let mut block = Vec::new();
        for (name, value) in [
            (":method", "GET"),
            (":scheme", "http"),
            (":path", path),
            (":authority", "localhost"),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut block,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        block
    }

    #[test]
    fn reset_during_socket_backpressure_cleans_up_before_drain_and_preserves_wire_order() {
        for mode in 0..3 {
            for stage in [BlockAt::Headers, BlockAt::Data] {
                let fixture = Fixture::spawn(mode, stage, Duration::from_secs(15));
                let (mut client, mut header_block) = fixture.begin();
                // Flow credit remains much larger than the complete response;
                // only socket backpressure can stop this already-selected work.
                write_frame(&mut client, 6, 0, 0, b"blocked!");
                write_frame(&mut client, 4, 0, 0, &[0, 5, 0, 0, 0x80, 0]);
                let mut refused = headers("/next");
                refused.extend_from_slice(b"\x40\x07x-proof\x08retained");
                let split = refused.len() - 4;
                write_frame(&mut client, 1, 1, 3, &refused[..split]);
                write_frame(&mut client, 9, 4, 3, &refused[split..]);
                write_frame(&mut client, 3, 0, 1, &rst_stream_payload(8));
                fixture.await_cleanup();

                // Only now release TCP backpressure. The old producer is gone;
                // retained frame bytes and a whole field section still finish.
                match stage {
                    BlockAt::Headers => {
                        loop {
                            let (kind, flags, id, payload) = read_frame(&mut client);
                            assert_eq!((kind, id), (9, 1), "control cannot split a field section");
                            header_block.extend(payload);
                            if flags & 4 != 0 {
                                break;
                            }
                        }
                        let mut decoder = fastapi_http::http2::HpackDecoder::new();
                        decoder.set_max_header_list_size(RESPONSE_BYTES + 1_024);
                        let decoded = decoder
                            .decode(&header_block)
                            .expect("complete retained field section");
                        let large = decoded.iter().find(|(name, _)| name == b"x-large").unwrap();
                        assert_eq!(large.1.len(), RESPONSE_BYTES);
                        assert!(large.1.iter().all(|&byte| byte == b'h'));
                        assert_eq!(read_frame(&mut client), (6, 1, 0, b"blocked!".to_vec()));
                    }
                    BlockAt::Data => {
                        let mut total = 16_384;
                        loop {
                            let (kind, flags, id, payload) = read_frame(&mut client);
                            if kind == 6 {
                                assert_eq!((flags, id, payload), (1, 0, b"blocked!".to_vec()));
                                break;
                            }
                            assert_eq!((kind, flags, id), (0, 0, 1));
                            assert!(payload.iter().all(|&byte| byte == 0xa5));
                            total += payload.len();
                        }
                        assert!(
                            total < RESPONSE_BYTES,
                            "reset must stop the unsent body tail"
                        );
                    }
                }
                assert_eq!(read_frame(&mut client), (4, 1, 0, Vec::new()));
                assert_eq!(
                    read_frame(&mut client),
                    (3, 0, 3, rst_stream_payload(7).to_vec())
                );
                let mut next = headers("/next");
                next.push(0xbe); // dynamic entry from the refused request
                write_frame(&mut client, 1, 5, 5, &next);
                let block = read_header_block(&mut client, 5);
                let fields = fastapi_http::http2::HpackDecoder::new()
                    .decode(&block)
                    .unwrap();
                assert!(fields.contains(&(b":status".to_vec(), b"200".to_vec())));
                assert_eq!(read_data_body(&mut client, 5), b"retained");
                assert_eq!(fixture.probe.cleanups.load(Ordering::SeqCst), 1);
                fixture.stop(client);
            }
        }
    }

    #[test]
    fn partial_peer_frame_deadline_applies_during_socket_backpressure() {
        for mode in 0..3 {
            let fixture = Fixture::spawn(mode, BlockAt::Data, Duration::from_millis(300));
            let (mut client, _) = fixture.begin();
            client
                .write_all(&[0, 0, 8, 6])
                .expect("incomplete PING header");
            fixture.await_cleanup();
            fixture.stop(client);
        }
    }

    #[test]
    fn output_idle_timeout_closes_backpressured_headers_and_data_before_cleanup() {
        for mode in 0..3 {
            for stage in [BlockAt::Headers, BlockAt::Data] {
                let fixture = Fixture::spawn_with_write_timeout(
                    mode,
                    stage,
                    Duration::from_secs(15),
                    Duration::from_millis(250),
                );
                let (mut client, _) = fixture.begin();
                // The peer grants ample flow credit but stops reading TCP.
                // Cleanup must complete before reading can relieve backpressure.
                fixture.await_cleanup();
                let mut tail = Vec::new();
                match client.read_to_end(&mut tail) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                    Err(error) => panic!("timed-out transport must close: {error}"),
                }
                assert!(
                    tail.len() < RESPONSE_BYTES,
                    "unsent output must be abandoned"
                );
                let mut remaining = tail.as_slice();
                while remaining.len() >= 9 {
                    let length = (usize::from(remaining[0]) << 16)
                        | (usize::from(remaining[1]) << 8)
                        | usize::from(remaining[2]);
                    if matches!(remaining[3], 0 | 1) {
                        assert_eq!(remaining[4] & 1, 0, "timeout cannot emit END_STREAM");
                    }
                    if remaining.len() < 9 + length {
                        break;
                    }
                    remaining = &remaining[9 + length..];
                }
                fixture.stop(client);
            }
        }
    }
}

mod multiplexed_streams {
    use super::*;
    use asupersync::signal::ShutdownController;
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;

    type Event = (u32, &'static str);
    const LARGE_BYTES: usize = 131_089;

    struct WorkGuard(u32, mpsc::Sender<Event>);

    impl Drop for WorkGuard {
        fn drop(&mut self) {
            let _ = self.1.send((self.0, "dropped"));
        }
    }

    struct QuietProducer {
        ready: Pin<Box<dyn Future<Output = ()> + Send>>,
        sent: bool,
        id: u32,
        events: mpsc::Sender<Event>,
    }

    impl asupersync::stream::Stream for QuietProducer {
        type Item = Vec<u8>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            task: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Vec<u8>>> {
            if self.sent {
                return std::task::Poll::Ready(None);
            }
            std::task::ready!(self.ready.as_mut().poll(task));
            self.sent = true;
            std::task::Poll::Ready(Some(b"resumed".to_vec()))
        }
    }

    impl Drop for QuietProducer {
        fn drop(&mut self) {
            let _ = self.events.send((self.id, "producer dropped"));
        }
    }

    fn response(
        ctx: &RequestContext,
        request: &mut Request,
        gate: Arc<ShutdownController>,
        events: mpsc::Sender<Event>,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let id = std::str::from_utf8(request.headers().get("x-stream").unwrap())
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let path = request.path().to_owned();
        let body = match request.body() {
            fastapi_core::Body::Bytes(bytes) => bytes.as_slice(),
            fastapi_core::Body::Empty | fastapi_core::Body::Stream { .. } => &[],
        };
        let echo = [
            request.headers().get("x-proof").unwrap_or(b"-"),
            b":".as_slice(),
            body,
        ]
        .concat();
        if path == "/function" {
            let function_events = events.clone();
            let function_gate = Arc::clone(&gate);
            ctx.function_cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    let _ = function_events.send((id, "function started"));
                    function_gate.subscribe().wait().await;
                    let _ = function_events.send((id, "function finished"));
                })
            }));
        }
        let cleanup_events = events.clone();
        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                let _ = cleanup_events.send((id, "cleanup"));
            })
        }));
        let background_events = events.clone();
        let background = fastapi_core::BackgroundTasks::new();
        background.add(move || {
            let _ = background_events.send((id, "background"));
        });
        request.insert_extension(background);
        let parent_cancelled = ctx.cx().is_cancel_requested();
        Box::pin(async move {
            let _guard = WorkGuard(id, events.clone());
            events.send((id, "started")).unwrap();
            if path == "/quiet" {
                return Response::ok().body(ResponseBody::stream(QuietProducer {
                    ready: Box::pin(async move { gate.subscribe().wait().await }),
                    sent: false,
                    id,
                    events,
                }));
            }
            let body = match path.as_str() {
                "/slow" => {
                    gate.subscribe().wait().await;
                    b"released".to_vec()
                }
                "/never" => std::future::pending::<Vec<u8>>().await,
                "/large" => vec![0x5a; LARGE_BYTES],
                "/blocked" => vec![0x5a; 32 * 1024 * 1024],
                "/echo" => echo,
                "/function" => b"after function teardown".to_vec(),
                _ if parent_cancelled => b"sibling context cancelled".to_vec(),
                _ => b"fast".to_vec(),
            };
            Response::ok().body(ResponseBody::Bytes(body))
        })
    }

    struct Fixture {
        server: Arc<TcpServer>,
        addr: SocketAddr,
        gate: Arc<ShutdownController>,
        events: mpsc::Receiver<Event>,
        seen: Vec<Event>,
        finished: mpsc::Receiver<u64>,
        release: Option<mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Fixture {
        fn spawn(mode: u8, timeout: Duration) -> Self {
            Self::spawn_config(
                mode,
                ServerConfig::new("127.0.0.1:0")
                    .with_request_timeout(asupersync::Time::from_millis(
                        u64::try_from(timeout.as_millis()).unwrap(),
                    ))
                    .with_request_read_timeout(Duration::from_secs(5))
                    .with_drain_timeout(Duration::from_millis(150)),
            )
        }

        fn spawn_config(mode: u8, config: ServerConfig) -> Self {
            // These scheduling probes retain complete request bodies until
            // finalization; streaming queue reclamation has its own probes.
            let server = Arc::new(TcpServer::new(
                config.with_body_streaming_threshold(usize::MAX),
            ));
            let gate = Arc::new(ShutdownController::new());
            let (events_tx, events) = mpsc::channel();
            let (addr_tx, addr_rx) = mpsc::channel();
            let (finished_tx, finished) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let thread_server = Arc::clone(&server);
            let handler_gate = Arc::clone(&gate);
            let thread = std::thread::spawn(move || {
                let runtime = http2_test_runtime();
                runtime.block_on(async move {
                    let cx = runtime_cx();
                    let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("bind multiplex server");
                    addr_tx.send(listener.local_addr().unwrap()).unwrap();
                    if mode == 2 {
                        let _ = thread_server
                            .serve_on_concurrent(&cx, listener, move |ctx, request| {
                                response(
                                    &ctx,
                                    request,
                                    Arc::clone(&handler_gate),
                                    events_tx.clone(),
                                )
                            })
                            .await;
                    } else {
                        let handler = move |ctx: &RequestContext, request: &mut Request| {
                            response(ctx, request, Arc::clone(&handler_gate), events_tx.clone())
                        };
                        let app = Arc::new(
                            App::builder()
                                .get("/slow", handler.clone())
                                .get("/never", handler.clone())
                                .get("/large", handler.clone())
                                .get("/blocked", handler.clone())
                                .get("/quiet", handler.clone())
                                .get("/fast", handler.clone())
                                .get("/function", handler.clone())
                                .post("/echo", handler)
                                .build(),
                        );
                        if mode == 0 {
                            let _ = thread_server
                                .serve_on_app_concurrent(&cx, listener, app)
                                .await;
                        } else {
                            let _ = thread_server.serve_on_handler(&cx, listener, app).await;
                        }
                    }
                    finished_tx
                        .send(thread_server.current_connections())
                        .unwrap();
                });
                // Keep the runtime alive so its destruction cannot hide leaked work.
                let _ = released.recv();
            });
            Self {
                server,
                addr: addr_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                gate,
                events,
                seen: Vec::new(),
                finished,
                release: Some(release),
                thread: Some(thread),
            }
        }

        fn connect(&self, window: u32) -> TcpStream {
            let mut client = TcpStream::connect(self.addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            h2_handshake_with_window(&mut client, window);
            client
        }

        fn await_event(&mut self, event: Event) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !self.seen.contains(&event) {
                self.seen.push(
                    self.events
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(|error| {
                            panic!("missing {event:?}, saw {:?}: {error}", self.seen)
                        }),
                );
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.shutdown();
            self.gate.shutdown();
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            if let Some(thread) = self.thread.take() {
                let result = thread.join();
                if !std::thread::panicking() {
                    result.expect("multiplex server thread");
                }
            }
        }
    }

    fn headers(id: u32, path: &str) -> Vec<u8> {
        let mut block = Vec::new();
        let id = id.to_string();
        for (name, value) in [
            (":method", if path == "/echo" { "POST" } else { "GET" }),
            (":scheme", "http"),
            (":path", path),
            (":authority", "localhost"),
            ("x-stream", id.as_str()),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut block,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        block
    }

    #[derive(Default)]
    struct Received {
        status: String,
        body: Vec<u8>,
        ended: bool,
    }

    fn receive_until(client: &mut TcpStream, replies: &mut BTreeMap<u32, Received>, ids: &[u32]) {
        while !ids
            .iter()
            .all(|id| replies.get(id).is_some_and(|reply| reply.ended))
        {
            let (kind, flags, id, payload) = read_frame(client);
            match kind {
                1 => {
                    assert_ne!(flags & 4, 0, "small response headers must fit one frame");
                    let fields = fastapi_http::http2::HpackDecoder::new()
                        .decode(&payload)
                        .unwrap();
                    let status = fields.iter().find(|(name, _)| name == b":status").unwrap();
                    let reply = replies.entry(id).or_default();
                    reply.status = String::from_utf8(status.1.clone()).unwrap();
                    reply.ended |= flags & 1 != 0;
                }
                0 => {
                    let reply = replies.entry(id).or_default();
                    assert!(!reply.ended, "data after END_STREAM");
                    reply.body.extend_from_slice(&payload);
                    reply.ended = flags & 1 != 0;
                    if !payload.is_empty() {
                        let credit = window_update_payload(u32::try_from(payload.len()).unwrap());
                        write_frame(client, 8, 0, 0, &credit);
                        write_frame(client, 8, 0, id, &credit);
                    }
                }
                4 | 8 => {}
                _ => panic!(
                    "unexpected frame during concurrent dispatch: {:?}",
                    (kind, flags, id, payload)
                ),
            }
        }
    }

    fn receive_reset(client: &mut TcpStream, expected_id: u32, expected_code: u32) {
        loop {
            let (kind, _, id, payload) = read_frame(client);
            if matches!(kind, 4 | 8) {
                continue;
            }
            assert_eq!((kind, id), (3, expected_id));
            assert_eq!(payload, expected_code.to_be_bytes());
            return;
        }
    }

    fn output_timeout_config(timeout: Duration) -> ServerConfig {
        ServerConfig::new("127.0.0.1:0")
            .with_request_timeout_secs(5)
            .with_request_read_timeout(Duration::from_secs(15))
            .with_response_write_timeout(timeout)
            .with_drain_timeout(Duration::from_millis(200))
    }

    #[test]
    fn output_flow_timeout_ignores_unrelated_progress_and_preserves_siblings() {
        for mode in 0..3 {
            for stream_credit in [true, false] {
                let mut fixture =
                    Fixture::spawn_config(mode, output_timeout_config(Duration::from_millis(250)));
                let mut client = fixture.connect(if stream_credit { 0 } else { 200_000 });
                write_frame(&mut client, 1, 5, 1, &headers(1, "/large"));
                read_header_block(&mut client, 1);
                if !stream_credit {
                    let mut received = 0;
                    while received < 65_535 {
                        let (kind, flags, id, bytes) = read_frame(&mut client);
                        assert_eq!((kind, flags, id), (0, 0, 1));
                        received += bytes.len();
                    }
                    assert_eq!(received, 65_535, "connection credit is exhausted");
                }
                write_frame(&mut client, 1, 5, 3, &headers(3, "/slow"));
                fixture.await_event((3, "started"));
                let mut reset = false;
                for _ in 0..12 {
                    // Credit for the wrong window and successful PING replies
                    // cannot renew stream 1's own stalled output budget.
                    write_frame(
                        &mut client,
                        8,
                        0,
                        if stream_credit { 0 } else { 1 },
                        &window_update_payload(1),
                    );
                    write_frame(&mut client, 6, 0, 0, b"activity");
                    loop {
                        let (kind, flags, id, bytes) = read_frame(&mut client);
                        if kind == 6 {
                            assert_eq!((flags, id, bytes), (1, 0, b"activity".to_vec()));
                            break;
                        }
                        assert_eq!((kind, id, bytes), (3, 1, rst_stream_payload(8).to_vec()));
                        assert!(!reset, "reset exactly once");
                        reset = true;
                    }
                    if reset {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                assert!(
                    reset,
                    "unrelated peer activity must not extend the deadline"
                );
                fixture.await_event((1, "cleanup"));
                assert!(!fixture.seen.contains(&(1, "background")));
                assert!(!fixture.seen.contains(&(3, "cleanup")));
                if stream_credit {
                    write_frame(&mut client, 8, 0, 3, &window_update_payload(1024));
                } else {
                    write_frame(&mut client, 8, 0, 0, &window_update_payload(65_535));
                }
                fixture.gate.shutdown();
                let mut replies = BTreeMap::new();
                receive_until(&mut client, &mut replies, &[3]);
                assert_eq!(replies[&3].body, b"released");
                write_frame(&mut client, 1, 5, 5, &headers(5, "/fast"));
                if stream_credit {
                    write_frame(&mut client, 8, 0, 5, &window_update_payload(1024));
                }
                receive_until(&mut client, &mut replies, &[5]);
                assert_eq!(replies[&5].body, b"fast");
            }
        }
    }

    #[test]
    fn output_flow_timeout_renews_on_data_and_zero_disables_it() {
        for mode in 0..3 {
            for disabled in [false, true] {
                let interval = if disabled {
                    Duration::ZERO
                } else {
                    Duration::from_millis(250)
                };
                let mut fixture = Fixture::spawn_config(mode, output_timeout_config(interval));
                let mut client = fixture.connect(u32::from(!disabled));
                write_frame(&mut client, 1, 5, 1, &headers(1, "/fast"));
                read_header_block(&mut client, 1);
                let began = Instant::now();
                let mut body = Vec::new();
                if disabled {
                    std::thread::sleep(Duration::from_millis(400));
                    write_frame(&mut client, 8, 0, 1, &window_update_payload(4));
                    body = read_data_body(&mut client, 1);
                } else {
                    for index in 0..4 {
                        if index != 0 {
                            std::thread::sleep(Duration::from_millis(120));
                            write_frame(&mut client, 8, 0, 1, &window_update_payload(1));
                        }
                        let (kind, flags, id, bytes) = read_frame(&mut client);
                        assert_eq!((kind, id, bytes.len()), (0, 1, 1));
                        assert_eq!(flags & 1, u8::from(index == 3));
                        body.extend(bytes);
                    }
                    assert!(
                        began.elapsed() > interval,
                        "idle timeout is not a total deadline"
                    );
                }
                assert_eq!(body, b"fast");
                fixture.await_event((1, "cleanup"));
                assert!(fixture.seen.contains(&(1, "background")));
            }
        }
    }

    #[test]
    fn quiet_response_producer_survives_output_idle_timeout() {
        for mode in 0..3 {
            let mut fixture =
                Fixture::spawn_config(mode, output_timeout_config(Duration::from_millis(100)));
            let mut client = fixture.connect(65_535);
            write_frame(&mut client, 1, 5, 1, &headers(1, "/quiet"));
            read_header_block(&mut client, 1);
            std::thread::sleep(Duration::from_millis(300));
            write_frame(&mut client, 6, 0, 0, b"producer");
            assert_eq!(read_frame(&mut client), (6, 1, 0, b"producer".to_vec()));
            fixture.gate.shutdown();
            assert_eq!(read_data_body(&mut client, 1), b"resumed");
            fixture.await_event((1, "cleanup"));
            let position = |event| {
                fixture
                    .seen
                    .iter()
                    .position(|seen| *seen == (1, event))
                    .unwrap()
            };
            assert!(position("producer dropped") < position("background"));
            assert!(position("background") < position("cleanup"));
        }
    }

    #[test]
    fn socket_timeout_cleans_up_a_flow_expired_sibling_with_full_control_queue() {
        for mode in 0..3 {
            let mut fixture =
                Fixture::spawn_config(mode, output_timeout_config(Duration::from_millis(500)));
            let mut client = fixture.connect(0);
            write_frame(&mut client, 1, 5, 1, &headers(1, "/fast"));
            read_header_block(&mut client, 1);
            write_frame(&mut client, 1, 5, 3, &headers(3, "/blocked"));
            write_frame(
                &mut client,
                8,
                0,
                3,
                &window_update_payload(128 * 1024 * 1024),
            );
            write_frame(
                &mut client,
                8,
                0,
                0,
                &window_update_payload(128 * 1024 * 1024),
            );
            read_header_block(&mut client, 3);
            let (kind, flags, id, _) = read_frame(&mut client);
            assert_eq!((kind, flags, id), (0, 0, 3));
            // Stop reading a body larger than TCP buffers and fill the bounded
            // control queue. Stream 1 expires before its reset can be written.
            for _ in 0..62 {
                write_frame(&mut client, 6, 0, 0, b"backlog!");
            }
            fixture.await_event((1, "cleanup"));
            fixture.await_event((3, "cleanup"));
            assert!(!fixture.seen.contains(&(1, "background")));
            assert!(!fixture.seen.contains(&(3, "background")));
        }
    }

    #[test]
    fn drain_announces_the_admission_cutoff_before_a_pending_handler_completes() {
        for mode in 0..3 {
            for limit_reached in [false, true] {
                let config = ServerConfig::new("127.0.0.1:0")
                    .with_request_timeout_secs(10)
                    .with_drain_timeout_secs(10)
                    .with_max_requests_per_connection(if limit_reached { 1 } else { 0 });
                let mut fixture = Fixture::spawn_config(mode, config);
                let mut client = fixture.connect(65_535);
                write_frame(&mut client, 1, 5, 1, &headers(1, "/slow"));
                fixture.await_event((1, "started"));
                if !limit_reached {
                    fixture.server.start_drain();
                }

                // The admitted handler stays gated until after GOAWAY.
                assert_eq!(
                    read_frame(&mut client),
                    (7, 0, 0, vec![0, 0, 0, 1, 0, 0, 0, 0])
                );
                // A request racing shutdown can be retried. It never dispatches.
                write_frame(&mut client, 1, 5, 3, &headers(3, "/fast"));
                receive_reset(&mut client, 3, 7);
                fixture.gate.shutdown();
                read_header_block(&mut client, 1);
                assert_eq!(read_data_body(&mut client, 1), b"released");
                fixture.await_event((1, "cleanup"));
                assert_connection_closed(&mut client);
                fixture.seen.extend(fixture.events.try_iter());
                assert!(!fixture.seen.iter().any(|&(id, _)| id == 3));
            }
        }
    }

    #[test]
    fn two_pending_handlers_are_polled_before_either_completes_in_every_dispatch_mode() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, Duration::from_secs(10));
            let mut client = fixture.connect(65_535);
            for id in [1, 3] {
                write_frame(&mut client, 1, 5, id, &headers(id, "/slow"));
            }
            fixture.await_event((1, "started"));
            fixture.await_event((3, "started"));
            fixture.gate.shutdown();
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[1, 3]);
            for id in [1, 3] {
                assert_eq!(replies[&id].status, "200");
                assert_eq!(replies[&id].body, b"released");
                fixture.await_event((id, "cleanup"));
            }
        }
    }

    #[test]
    fn zero_window_stream_does_not_block_fragmented_peer_headers_body_or_hpack() {
        for mode in 0..3 {
            let fixture = Fixture::spawn(mode, Duration::from_secs(10));
            let mut client = fixture.connect(0);
            let mut first = headers(1, "/large");
            first.extend_from_slice(b"\x40\x07x-proof\x06shared");
            write_frame(&mut client, 1, 5, 1, &first);
            let mut second = headers(3, "/echo");
            second.push(0xbe); // Dynamic entry introduced by the still-active stream 1.
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut second,
                b"content-length",
                b"3",
            );
            let split = second.len() / 2;
            write_frame(&mut client, 1, 0, 3, &second[..split]);
            write_frame(&mut client, 9, 4, 3, &second[split..]);
            write_frame(&mut client, 0, 1, 3, b"abc");
            write_frame(&mut client, 8, 0, 3, &window_update_payload(1024));
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[3]);
            assert_eq!(replies[&3].status, "200");
            assert_eq!(replies[&3].body, b"shared:abc");
            assert!(
                replies
                    .get(&1)
                    .is_none_or(|reply| reply.body.is_empty() && !reply.ended)
            );
            write_frame(&mut client, 8, 0, 1, &window_update_payload(65_535));
            receive_until(&mut client, &mut replies, &[1]);
            assert_eq!(replies[&1].body, vec![0x5a; LARGE_BYTES]);
        }
    }

    #[test]
    fn resetting_one_handler_preserves_siblings_and_connection_reuse() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, Duration::from_secs(10));
            let mut client = fixture.connect(65_535);
            for id in [1, 3] {
                write_frame(&mut client, 1, 5, id, &headers(id, "/never"));
                fixture.await_event((id, "started"));
            }
            write_frame(&mut client, 3, 0, 1, &rst_stream_payload(8));
            fixture.await_event((1, "cleanup"));
            assert!(fixture.seen.contains(&(1, "dropped")));
            assert!(!fixture.seen.contains(&(1, "background")));
            assert!(!fixture.seen.contains(&(3, "dropped")));
            write_frame(&mut client, 1, 5, 5, &headers(5, "/fast"));
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[5]);
            assert_eq!(replies[&5].body, b"fast");
            write_frame(&mut client, 3, 0, 3, &rst_stream_payload(8));
            fixture.await_event((3, "cleanup"));
            assert!(!fixture.seen.contains(&(3, "background")));
        }
    }

    #[test]
    fn handler_timeout_does_not_cancel_a_siblings_unfinished_upload() {
        for mode in 0..3 {
            let fixture = Fixture::spawn(mode, Duration::from_millis(250));
            let mut client = fixture.connect(65_535);
            write_frame(&mut client, 1, 5, 1, &headers(1, "/never"));
            write_frame(&mut client, 1, 4, 3, &headers(3, "/echo"));
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[1]);
            assert_eq!(replies[&1].status, "504");
            write_frame(&mut client, 0, 1, 3, b"after timeout");
            receive_until(&mut client, &mut replies, &[3]);
            assert_eq!(replies[&3].status, "200");
            assert_eq!(replies[&3].body, b"-:after timeout");
        }
    }

    #[test]
    fn aggregate_request_budget_refuses_only_the_excess_upload_and_is_reusable() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn_config(
                mode,
                ServerConfig::new("127.0.0.1:0")
                    .with_http2_max_buffered_request_bytes(8)
                    .with_drain_timeout(Duration::from_millis(150)),
            );
            let mut client = fixture.connect(65_535);
            write_frame(&mut client, 1, 4, 1, &headers(1, "/slow"));
            write_frame(&mut client, 0, 1, 1, b"123456");
            fixture.await_event((1, "started"));

            // The six bytes stay charged while their handler is pending. A
            // second otherwise valid upload cannot exceed the shared cap.
            write_frame(&mut client, 1, 4, 3, &headers(3, "/echo"));
            write_frame(&mut client, 0, 1, 3, b"abc");
            receive_reset(&mut client, 3, 7);
            fixture.seen.extend(fixture.events.try_iter());
            assert!(!fixture.seen.contains(&(3, "started")));
            assert!(!fixture.seen.contains(&(1, "dropped")));

            fixture.gate.shutdown();
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[1]);
            assert_eq!(replies[&1].body, b"released");
            fixture.await_event((1, "cleanup"));

            // Cleanup releases the retained bytes so the full cap is usable
            // by a later stream on this same connection.
            write_frame(&mut client, 1, 4, 5, &headers(5, "/echo"));
            write_frame(&mut client, 0, 1, 5, b"12345678");
            receive_until(&mut client, &mut replies, &[5]);
            assert_eq!(replies[&5].status, "200");
            assert_eq!(replies[&5].body, b"-:12345678");
        }
    }

    #[test]
    fn function_teardown_precedes_response_without_blocking_a_sibling() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, Duration::from_secs(10));
            let mut client = fixture.connect(65_535);
            write_frame(&mut client, 1, 5, 1, &headers(1, "/function"));
            fixture.await_event((1, "function started"));
            write_frame(&mut client, 1, 5, 3, &headers(3, "/fast"));
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[3]);
            assert_eq!(replies[&3].body, b"fast");
            assert!(
                !replies.contains_key(&1),
                "function teardown precedes response headers"
            );

            fixture.gate.shutdown();
            receive_until(&mut client, &mut replies, &[1]);
            assert_eq!(replies[&1].status, "200");
            assert_eq!(replies[&1].body, b"after function teardown");
            fixture.await_event((1, "cleanup"));
            let function = fixture
                .seen
                .iter()
                .position(|event| *event == (1, "function finished"))
                .unwrap();
            let request = fixture
                .seen
                .iter()
                .position(|event| *event == (1, "cleanup"))
                .unwrap();
            assert!(function < request);
        }
    }

    #[test]
    fn function_teardown_timeout_resumes_cleanup_and_preserves_siblings() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, Duration::from_millis(250));
            let mut client = fixture.connect(65_535);
            write_frame(&mut client, 1, 5, 1, &headers(1, "/function"));
            fixture.await_event((1, "function started"));
            write_frame(&mut client, 1, 4, 3, &headers(3, "/echo"));
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[1]);
            assert_eq!(
                replies[&1].status, "504",
                "function teardown shares the handler deadline"
            );
            write_frame(&mut client, 0, 1, 3, b"still live");
            receive_until(&mut client, &mut replies, &[3]);
            assert_eq!(replies[&3].status, "200");
            assert_eq!(replies[&3].body, b"-:still live");
            fixture.seen.extend(fixture.events.try_iter());
            assert!(!fixture.seen.contains(&(1, "function finished")));

            fixture.gate.shutdown();
            fixture.await_event((1, "cleanup"));
            for stage in ["function started", "function finished", "cleanup"] {
                assert_eq!(
                    fixture
                        .seen
                        .iter()
                        .filter(|event| **event == (1, stage))
                        .count(),
                    1,
                    "interrupted function teardown must resume exactly once: {stage}"
                );
            }
        }
    }

    #[test]
    fn malformed_streams_preserve_pending_siblings_and_new_dispatch() {
        for mode in 0..3 {
            for failure in [
                "length",
                "zero window",
                "window overflow",
                "data after end",
                "headers after end",
            ] {
                let mut fixture = Fixture::spawn(mode, Duration::from_secs(10));
                let mut client = fixture.connect(65_535);
                write_frame(&mut client, 1, 5, 1, &headers(1, "/never"));
                fixture.await_event((1, "started"));
                let ended = matches!(failure, "data after end" | "headers after end");
                let mut bad = headers(3, if ended { "/never" } else { "/echo" });
                if failure == "length" {
                    fastapi_http::http2::hpack_encode_literal_without_indexing(
                        &mut bad,
                        b"content-length",
                        b"2",
                    );
                }
                write_frame(&mut client, 1, if ended { 5 } else { 4 }, 3, &bad);
                let code = match failure {
                    "length" => {
                        write_frame(&mut client, 0, 1, 3, b"abc");
                        1
                    }
                    "zero window" => {
                        write_frame(&mut client, 8, 0, 3, &0_u32.to_be_bytes());
                        1
                    }
                    "window overflow" => {
                        write_frame(&mut client, 8, 0, 3, &0x7fff_ffff_u32.to_be_bytes());
                        3
                    }
                    "data after end" => {
                        fixture.await_event((3, "started"));
                        write_frame(&mut client, 0, 1, 3, b"late");
                        5
                    }
                    "headers after end" => {
                        fixture.await_event((3, "started"));
                        write_frame(&mut client, 1, 5, 3, &[]);
                        5
                    }
                    _ => unreachable!(),
                };
                receive_reset(&mut client, 3, code);
                if ended {
                    fixture.await_event((3, "cleanup"));
                    assert!(!fixture.seen.contains(&(3, "background")));
                }
                write_frame(&mut client, 1, 5, 5, &headers(5, "/fast"));
                let mut replies = BTreeMap::new();
                receive_until(&mut client, &mut replies, &[5]);
                assert_eq!(replies[&5].body, b"fast", "mode {mode}, {failure}");
                fixture.seen.extend(fixture.events.try_iter());
                assert!(!fixture.seen.contains(&(1, "dropped")));
                if !ended {
                    assert!(!fixture.seen.contains(&(3, "started")));
                }
                write_frame(&mut client, 3, 0, 1, &rst_stream_payload(8));
                fixture.await_event((1, "cleanup"));
            }
        }
    }

    #[test]
    fn malformed_request_heads_reset_only_their_stream_and_preserve_hpack() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, Duration::from_secs(10));
            let mut client = fixture.connect(65_535);
            write_frame(&mut client, 1, 5, 1, &headers(1, "/slow"));
            fixture.await_event((1, "started"));
            for (case, (name, value)) in [
                (b":method".as_slice(), b"GET".as_slice()),
                (b"x-Upper", b"value"),
                (b"content-length", b"1, 2"),
                (b"x-field", b"value\r\ninjected: true"),
                (b"te", b"gzip"),
                (b"host", b"other.example"),
            ]
            .into_iter()
            .enumerate()
            {
                let id = 3 + u32::try_from(case).unwrap() * 4;
                let mut bad = headers(id, "/echo");
                fastapi_http::http2::hpack_encode_literal_without_indexing(&mut bad, name, value);
                // Even fields after the semantic error must update the shared
                // decoder. The next request refers to this exact dynamic entry.
                bad.extend_from_slice(b"\x40\x07x-proof\x06shared");
                let split = bad.len() - 3;
                write_frame(&mut client, 1, 1, id, &bad[..split]);
                write_frame(&mut client, 9, 4, id, &bad[split..]);
                receive_reset(&mut client, id, 1);

                let mut next = headers(id + 2, "/echo");
                next.push(0xbe);
                write_frame(&mut client, 1, 5, id + 2, &next);
                let mut replies = BTreeMap::new();
                receive_until(&mut client, &mut replies, &[id + 2]);
                assert_eq!(replies[&(id + 2)].status, "200");
                assert_eq!(replies[&(id + 2)].body, b"shared:");
                fixture.seen.extend(fixture.events.try_iter());
                assert!(!fixture.seen.contains(&(id, "started")));
                assert!(!fixture.seen.contains(&(1, "dropped")));
            }
            fixture.gate.shutdown();
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[1]);
            assert_eq!(replies[&1].body, b"released");
            fixture.await_event((1, "cleanup"));
        }
    }

    #[test]
    fn configured_head_limits_preserve_siblings_hpack_and_exact_boundaries() {
        for mode in 0..3 {
            for limit in ["path", "count", "line", "headers", "request"] {
                let mut config = output_timeout_config(Duration::from_secs(3));
                // The accepted POST /echo has six fields, a five-byte target,
                // a longest line of 21 bytes (:authority: localhost), and a
                // 265-byte decoded HTTP/2 field list including x-proof: shared.
                match limit {
                    "path" => config.parse_limits.max_request_line_len = 5,
                    "count" => config.parse_limits.max_header_count = 6,
                    "line" => config.parse_limits.max_header_line_len = 21,
                    "headers" => config.parse_limits.max_headers_size = 265,
                    "request" => config.parse_limits.max_request_size = 265,
                    _ => unreachable!(),
                }
                let mut fixture = Fixture::spawn_config(mode, config);
                let mut client = fixture.connect(65_535);
                write_frame(&mut client, 1, 5, 1, &headers(1, "/slow"));
                fixture.await_event((1, "started"));

                let path = if limit == "path" { "/echo?x" } else { "/echo" };
                let mut bad = headers(3, path);
                if limit != "path" {
                    let value = if limit == "line" {
                        b"1234567890123".as_slice()
                    } else {
                        b"x"
                    };
                    fastapi_http::http2::hpack_encode_literal_without_indexing(
                        &mut bad, b"x-limit", value,
                    );
                }
                // This dynamic insertion follows the offending field and is
                // fragmented across CONTINUATION. Refusal must still decode it.
                bad.extend_from_slice(b"\x40\x07x-proof\x06shared");
                let split = bad.len() - 3;
                write_frame(&mut client, 1, 1, 3, &bad[..split]);
                write_frame(&mut client, 9, 4, 3, &bad[split..]);
                receive_reset(&mut client, 3, 0xb);

                let mut accepted = headers(5, "/echo");
                accepted.push(0xbe); // The entry inserted by the refused stream.
                write_frame(&mut client, 1, 5, 5, &accepted);
                let mut replies = BTreeMap::new();
                receive_until(&mut client, &mut replies, &[5]);
                assert_eq!(replies[&5].status, "200", "mode {mode}, {limit}");
                assert_eq!(replies[&5].body, b"shared:", "mode {mode}, {limit}");
                fixture.seen.extend(fixture.events.try_iter());
                assert!(!fixture.seen.contains(&(3, "started")), "{limit}");
                assert!(!fixture.seen.contains(&(1, "dropped")), "{limit}");

                fixture.gate.shutdown();
                receive_until(&mut client, &mut replies, &[1]);
                assert_eq!(replies[&1].body, b"released");
                fixture.await_event((1, "cleanup"));
            }
        }
    }

    #[test]
    fn configured_trailer_limits_preserve_siblings_and_compression_state() {
        for mode in 0..3 {
            for limit in ["count", "line", "headers", "request"] {
                let mut config = output_timeout_config(Duration::from_secs(3));
                match limit {
                    "count" => config.parse_limits.max_header_count = 6,
                    "line" => config.parse_limits.max_header_line_len = 21,
                    "headers" => config.parse_limits.max_headers_size = 265,
                    // POST /echo: 220; DATA: 4; x-proof: shared trailer: 45.
                    "request" => config.parse_limits.max_request_size = 268,
                    _ => unreachable!(),
                }
                let mut fixture = Fixture::spawn_config(mode, config);
                let mut client = fixture.connect(65_535);
                write_frame(&mut client, 1, 5, 1, &headers(1, "/slow"));
                fixture.await_event((1, "started"));
                write_frame(&mut client, 1, 4, 3, &headers(3, "/echo"));
                write_frame(&mut client, 0, 0, 3, b"data");

                let mut trailers = Vec::new();
                let repeated = match limit {
                    "count" => 6,
                    "headers" => 7,
                    _ => 0,
                };
                for _ in 0..repeated {
                    fastapi_http::http2::hpack_encode_literal_without_indexing(
                        &mut trailers,
                        b"x-a",
                        b"",
                    );
                }
                if limit == "line" {
                    fastapi_http::http2::hpack_encode_literal_without_indexing(
                        &mut trailers,
                        b"x-limit",
                        b"1234567890123",
                    );
                }
                trailers.extend_from_slice(b"\x40\x07x-proof\x06shared");
                let split = trailers.len() - 3;
                write_frame(&mut client, 1, 1, 3, &trailers[..split]);
                write_frame(&mut client, 9, 4, 3, &trailers[split..]);
                receive_reset(&mut client, 3, 0xb);

                let mut accepted = headers(5, "/echo");
                accepted.push(0xbe);
                write_frame(&mut client, 1, 5, 5, &accepted);
                let mut replies = BTreeMap::new();
                receive_until(&mut client, &mut replies, &[5]);
                assert_eq!(replies[&5].body, b"shared:", "mode {mode}, {limit}");
                fixture.seen.extend(fixture.events.try_iter());
                assert!(!fixture.seen.contains(&(3, "started")), "{limit}");
                assert!(!fixture.seen.contains(&(1, "dropped")), "{limit}");

                // One fewer DATA byte puts the complete request exactly on
                // the total budget: 220-byte head + 3 DATA + 45 trailers.
                write_frame(&mut client, 1, 4, 7, &headers(7, "/echo"));
                write_frame(&mut client, 0, 0, 7, b"abc");
                write_frame(&mut client, 1, 5, 7, &[0xbe]);
                receive_until(&mut client, &mut replies, &[7]);
                assert_eq!(replies[&7].body, b"-:abc");
                fixture.gate.shutdown();
                receive_until(&mut client, &mut replies, &[1]);
                assert_eq!(replies[&1].body, b"released");
            }
        }
    }

    #[test]
    fn malformed_request_trailers_reset_only_their_stream_and_preserve_hpack() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, Duration::from_secs(10));
            let mut client = fixture.connect(65_535);
            write_frame(&mut client, 1, 5, 1, &headers(1, "/slow"));
            fixture.await_event((1, "started"));
            for (case, (ends, name, value)) in [
                (false, b"x-field".as_slice(), b"value".as_slice()),
                (true, b":path", b"/changed"),
                (true, b"content-length", b"3"),
                (true, b"x-Upper", b"value"),
                (true, b"x-field", b"bad\0value"),
            ]
            .into_iter()
            .enumerate()
            {
                let id = 3 + u32::try_from(case).unwrap() * 4;
                write_frame(&mut client, 1, 4, id, &headers(id, "/echo"));
                write_frame(&mut client, 0, 0, id, b"abc");
                let mut trailers = Vec::new();
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut trailers,
                    name,
                    value,
                );
                trailers.extend_from_slice(b"\x40\x07x-proof\x07trailer");
                let split = trailers.len() - 3;
                write_frame(&mut client, 1, u8::from(ends), id, &trailers[..split]);
                write_frame(&mut client, 9, 4, id, &trailers[split..]);
                receive_reset(&mut client, id, 1);

                let mut next = headers(id + 2, "/echo");
                next.push(0xbe);
                write_frame(&mut client, 1, 5, id + 2, &next);
                let mut replies = BTreeMap::new();
                receive_until(&mut client, &mut replies, &[id + 2]);
                assert_eq!(replies[&(id + 2)].status, "200");
                assert_eq!(replies[&(id + 2)].body, b"trailer:");
                fixture.seen.extend(fixture.events.try_iter());
                assert!(!fixture.seen.contains(&(id, "started")));
                assert!(!fixture.seen.contains(&(1, "dropped")));
            }
            fixture.gate.shutdown();
            let mut replies = BTreeMap::new();
            receive_until(&mut client, &mut replies, &[1]);
            assert_eq!(replies[&1].body, b"released");
            fixture.await_event((1, "cleanup"));
        }
    }

    #[test]
    fn malformed_hpack_and_continuations_still_abort_and_clean_up_siblings() {
        for mode in 0..3 {
            for malformed_hpack in [true, false] {
                let mut fixture = Fixture::spawn(mode, Duration::from_secs(10));
                let mut client = fixture.connect(65_535);
                write_frame(&mut client, 1, 5, 1, &headers(1, "/never"));
                fixture.await_event((1, "started"));
                if malformed_hpack {
                    // An indexed HPACK field with index zero is invalid.
                    write_frame(&mut client, 1, 5, 3, &[0x80]);
                } else {
                    let block = headers(3, "/echo");
                    write_frame(&mut client, 1, 1, 3, &block[..block.len() / 2]);
                    // PING cannot interleave a contiguous field section.
                    write_frame(&mut client, 6, 0, 0, b"badorder");
                }
                assert_connection_closed(&mut client);
                fixture.await_event((1, "cleanup"));
                assert!(fixture.seen.contains(&(1, "dropped")));
                assert!(!fixture.seen.contains(&(1, "background")));
                assert!(!fixture.seen.contains(&(3, "started")));
            }
        }
    }

    #[test]
    fn force_shutdown_drops_and_cleans_every_active_stream_before_returning() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, Duration::from_secs(30));
            let mut client = fixture.connect(65_535);
            for id in [1, 3] {
                write_frame(&mut client, 1, 5, id, &headers(id, "/never"));
                fixture.await_event((id, "started"));
            }
            fixture.server.shutdown();
            assert_eq!(
                fixture
                    .finished
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap(),
                0
            );
            fixture.seen.extend(fixture.events.try_iter());
            for id in [1, 3] {
                let dropped = fixture
                    .seen
                    .iter()
                    .position(|event| *event == (id, "dropped"))
                    .unwrap();
                let cleaned = fixture
                    .seen
                    .iter()
                    .position(|event| *event == (id, "cleanup"))
                    .unwrap();
                assert!(dropped < cleaned);
                assert_eq!(
                    fixture
                        .seen
                        .iter()
                        .filter(|event| **event == (id, "cleanup"))
                        .count(),
                    1
                );
                assert!(!fixture.seen.contains(&(id, "background")));
            }
            // Draining precedes the forced close of both unfinished handlers.
            assert_eq!(
                read_frame(&mut client),
                (7, 0, 0, vec![0, 0, 0, 3, 0, 0, 0, 0])
            );
            assert_connection_closed(&mut client);
        }
    }
}

mod progressive_uploads {
    use super::*;
    use asupersync::signal::ShutdownController;
    use asupersync::stream::StreamExt;
    use fastapi_core::Body;
    use std::future::Future;
    use std::pin::Pin;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Event {
        Started(u32, bool, Option<usize>),
        Chunk(u32, usize),
        Finished(u32, usize),
        Dropped(u32),
        Revoked(u32, bool),
        Cleaned(u32),
        Background(u32),
    }

    struct WorkGuard(u32, mpsc::Sender<Event>);

    impl Drop for WorkGuard {
        fn drop(&mut self) {
            let _ = self.1.send(Event::Dropped(self.0));
        }
    }

    fn consume(
        ctx: &RequestContext,
        request: &mut Request,
        gate: Arc<ShutdownController>,
        events: mpsc::Sender<Event>,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let id = std::str::from_utf8(request.headers().get("x-stream").unwrap())
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let path = request.path().to_owned();
        let trailers = request.trailer_handle();
        let body = request.take_body();
        let (streaming, length) = match &body {
            Body::Stream { content_length, .. } => (true, *content_length),
            Body::Bytes(bytes) => (false, Some(bytes.len())),
            Body::Empty => (false, Some(0)),
        };
        let cleanup_events = events.clone();
        let background_events = events.clone();
        let background = fastapi_core::BackgroundTasks::new();
        background.add(move || {
            let _ = background_events.send(Event::Background(id));
        });
        request.insert_extension(background);

        if path == "/retain" || path == "/early" {
            // Moving a body out of the handler must not let it outlive the
            // request. Cleanup deliberately polls it after transport teardown.
            let early = path == "/early";
            let (mut stream, _) = body.into_stream().expect("streamed retained body");
            ctx.cleanup_stack().push(Box::new(move || {
                Box::pin(async move {
                    let revoked = matches!(stream.next().await, Some(Err(_)));
                    let _ = cleanup_events.send(Event::Revoked(id, revoked));
                    if early {
                        gate.subscribe().wait().await;
                    }
                    let _ = cleanup_events.send(Event::Cleaned(id));
                })
            }));
            return Box::pin(async move {
                let _guard = WorkGuard(id, events.clone());
                events.send(Event::Started(id, streaming, length)).unwrap();
                if early {
                    return Response::ok().body(ResponseBody::Bytes(b"early".to_vec()));
                }
                std::future::pending().await
            });
        }

        ctx.cleanup_stack().push(Box::new(move || {
            Box::pin(async move {
                let _ = cleanup_events.send(Event::Cleaned(id));
            })
        }));
        Box::pin(async move {
            let _guard = WorkGuard(id, events.clone());
            events.send(Event::Started(id, streaming, length)).unwrap();
            if path == "/gated" {
                gate.subscribe().wait().await;
            }
            let total = match body {
                Body::Empty => 0,
                Body::Bytes(bytes) => bytes.len(),
                body @ Body::Stream { .. } => {
                    let (mut stream, _) = body.into_stream().unwrap();
                    let mut total = 0;
                    while let Some(chunk) = stream.next().await {
                        let Ok(chunk) = chunk else {
                            // Even if application code ignores a body error,
                            // the owner must refuse a successful stream ending.
                            return Response::ok().body(ResponseBody::Bytes(b"ignored".to_vec()));
                        };
                        total += chunk.len();
                        events.send(Event::Chunk(id, chunk.len())).unwrap();
                    }
                    total
                }
            };
            events.send(Event::Finished(id, total)).unwrap();
            let mut response = total.to_string().into_bytes();
            if let Some(fields) = trailers.as_ref().and_then(|handle| handle.get()) {
                for value in fields.get_all("x-proof") {
                    response.push(b':');
                    response.extend_from_slice(value);
                }
            }
            Response::ok().body(ResponseBody::Bytes(response))
        })
    }

    struct Fixture {
        server: Arc<TcpServer>,
        addr: SocketAddr,
        gate: Arc<ShutdownController>,
        events: mpsc::Receiver<Event>,
        seen: Vec<Event>,
        finished: mpsc::Receiver<u64>,
        release: Option<mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Fixture {
        fn spawn(mode: u8, config: ServerConfig, app_limit: usize) -> Self {
            let server = Arc::new(TcpServer::new(config));
            let gate = Arc::new(ShutdownController::new());
            let (events_tx, events) = mpsc::channel();
            let (addr_tx, addr_rx) = mpsc::channel();
            let (finished_tx, finished) = mpsc::channel();
            let (release, released) = mpsc::channel();
            let thread_server = Arc::clone(&server);
            let handler_gate = Arc::clone(&gate);
            let thread = std::thread::spawn(move || {
                let runtime = http2_test_runtime();
                runtime.block_on(async move {
                    let cx = runtime_cx();
                    let listener = asupersync::net::TcpListener::bind("127.0.0.1:0")
                        .await
                        .expect("bind streaming upload server");
                    addr_tx.send(listener.local_addr().unwrap()).unwrap();
                    if mode == 2 {
                        let _ = thread_server
                            .serve_on_concurrent(&cx, listener, move |ctx, request| {
                                consume(&ctx, request, Arc::clone(&handler_gate), events_tx.clone())
                            })
                            .await;
                    } else {
                        let handler = move |ctx: &RequestContext, request: &mut Request| {
                            consume(ctx, request, Arc::clone(&handler_gate), events_tx.clone())
                        };
                        let app = Arc::new(
                            App::builder()
                                .config(fastapi_core::AppConfig::new().max_body_size(app_limit))
                                .post("/consume", handler.clone())
                                .post("/gated", handler.clone())
                                .post("/retain", handler.clone())
                                .post("/early", handler.clone())
                                .get("/fast", handler)
                                .build(),
                        );
                        if mode == 0 {
                            let _ = thread_server
                                .serve_on_app_concurrent(&cx, listener, app)
                                .await;
                        } else {
                            let _ = thread_server.serve_on_handler(&cx, listener, app).await;
                        }
                    }
                    finished_tx
                        .send(thread_server.current_connections())
                        .unwrap();
                });
                // Keeping the runtime alive makes shutdown ownership visible.
                let _ = released.recv();
            });
            Self {
                server,
                addr: addr_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                gate,
                events,
                seen: Vec::new(),
                finished,
                release: Some(release),
                thread: Some(thread),
            }
        }

        fn connect(&self) -> TcpStream {
            let mut client = TcpStream::connect(self.addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            client
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            h2_handshake_with_window(&mut client, 65_535);
            client
        }

        fn await_event(&mut self, event: Event) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !self.seen.contains(&event) {
                self.seen.push(
                    self.events
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(|error| {
                            panic!("missing {event:?}; saw {:?}: {error}", self.seen)
                        }),
                );
            }
        }

        fn assert_cancelled(&mut self, id: u32, retained: bool) {
            self.await_event(Event::Cleaned(id));
            self.seen.extend(self.events.try_iter());
            let dropped = self
                .seen
                .iter()
                .position(|event| *event == Event::Dropped(id))
                .unwrap();
            let cleaned = self
                .seen
                .iter()
                .position(|event| *event == Event::Cleaned(id))
                .unwrap();
            assert!(dropped < cleaned, "work must drop before request cleanup");
            assert!(!self.seen.contains(&Event::Background(id)));
            if retained {
                assert!(
                    self.seen.contains(&Event::Revoked(id, true)),
                    "{:?}",
                    self.seen
                );
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.shutdown();
            self.gate.shutdown();
            if let Some(release) = self.release.take() {
                let _ = release.send(());
            }
            if let Some(thread) = self.thread.take() {
                let result = thread.join();
                if !std::thread::panicking() {
                    result.expect("streaming upload server thread");
                }
            }
        }
    }

    fn config() -> ServerConfig {
        ServerConfig::new("127.0.0.1:0")
            .with_request_read_timeout(Duration::from_secs(5))
            .with_drain_timeout(Duration::from_millis(100))
    }

    fn headers(id: u32, path: &str, length: Option<usize>) -> Vec<u8> {
        let mut block = Vec::new();
        let id = id.to_string();
        for (name, value) in [
            (":method", if path == "/fast" { "GET" } else { "POST" }),
            (":scheme", "http"),
            (":path", path),
            (":authority", "localhost"),
            ("x-stream", id.as_str()),
        ] {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut block,
                name.as_bytes(),
                value.as_bytes(),
            );
        }
        if let Some(length) = length {
            fastapi_http::http2::hpack_encode_literal_without_indexing(
                &mut block,
                b"content-length",
                length.to_string().as_bytes(),
            );
        }
        block
    }

    fn assert_response(client: &mut TcpStream, id: u32, body: &[u8]) {
        let block = read_header_block(client, id);
        let fields = fastapi_http::http2::HpackDecoder::new()
            .decode(&block)
            .unwrap();
        assert!(fields.contains(&(b":status".to_vec(), b"200".to_vec())));
        assert_eq!(read_data_body(client, id), body);
    }

    fn assert_reset(client: &mut TcpStream, id: u32, code: u32) {
        loop {
            let (kind, flags, actual, payload) = read_frame(client);
            if actual == id && kind == 3 {
                assert_eq!(payload, code.to_be_bytes());
                return;
            }
            assert!(
                !(actual == id && matches!(kind, 0 | 1) && flags & 1 != 0),
                "invalid upload completed successfully"
            );
            assert!(
                matches!(kind, 4 | 6 | 8),
                "unexpected frame {kind} on {actual}"
            );
        }
    }

    #[test]
    fn handlers_observe_headers_and_first_data_before_end_stream_in_all_dispatch_modes() {
        for mode in 0..3 {
            for length in [None, Some(10)] {
                let settings = if length.is_some() {
                    config().with_body_streaming_threshold(4)
                } else {
                    config()
                };
                let mut fixture = Fixture::spawn(mode, settings, 1_048_576);
                let mut client = fixture.connect();
                write_frame(&mut client, 1, 4, 1, &headers(1, "/consume", length));
                fixture.await_event(Event::Started(1, true, length));
                write_frame(&mut client, 0, 0, 1, b"hello");
                fixture.await_event(Event::Chunk(1, 5));
                assert!(
                    !fixture
                        .seen
                        .iter()
                        .any(|event| matches!(event, Event::Finished(1, _)))
                );
                write_frame(&mut client, 0, 1, 1, b"world");
                assert_response(&mut client, 1, b"10");
                fixture.await_event(Event::Cleaned(1));
                assert!(fixture.seen.contains(&Event::Background(1)));
            }
        }
    }

    #[test]
    fn malformed_trailers_cancel_only_their_live_upload_and_revoke_retained_input() {
        for mode in 0..3 {
            for end_stream in [false, true] {
                let mut fixture = Fixture::spawn(mode, config(), 1_048_576);
                let mut client = fixture.connect();
                for id in [1, 3] {
                    write_frame(&mut client, 1, 4, id, &headers(id, "/retain", None));
                    fixture.await_event(Event::Started(id, true, None));
                }
                write_frame(&mut client, 0, 0, 3, b"queued upload");
                let mut trailers = Vec::new();
                fastapi_http::http2::hpack_encode_literal_without_indexing(
                    &mut trailers,
                    if end_stream { b":path" } else { b"x-end" },
                    b"/changed",
                );
                write_frame(&mut client, 1, 4 | u8::from(end_stream), 3, &trailers);
                assert_reset(&mut client, 3, 1);
                fixture.assert_cancelled(3, true);
                assert_eq!(
                    fixture
                        .seen
                        .iter()
                        .filter(|event| **event == Event::Cleaned(3))
                        .count(),
                    1,
                    "invalid trailers must finalize exactly once"
                );
                assert!(!fixture.seen.contains(&Event::Dropped(1)));

                // In-flight fields after the reset still update HPACK even
                // without END_STREAM, without reopening or killing a request.
                write_frame(&mut client, 1, 4, 3, b"\x40\x07x-proof\x05reset");
                let mut next = headers(5, "/fast", Some(0));
                next.push(0xbe);
                write_frame(&mut client, 1, 5, 5, &next);
                assert_response(&mut client, 5, b"0");
                fixture.seen.extend(fixture.events.try_iter());
                assert!(!fixture.seen.contains(&Event::Dropped(1)));
                assert!(!fixture.seen.contains(&Event::Background(3)));
                write_frame(&mut client, 3, 0, 1, &rst_stream_payload(8));
                fixture.assert_cancelled(1, true);
            }
        }
    }

    #[test]
    fn unread_upload_withholds_stream_credit_but_preserves_peer_requests() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, config(), 1_048_576);
            let mut client = fixture.connect();
            write_frame(&mut client, 1, 4, 1, &headers(1, "/gated", None));
            fixture.await_event(Event::Started(1, true, None));
            for size in [16_384, 16_384, 16_384, 16_383] {
                write_frame(&mut client, 0, 0, 1, &vec![b'a'; size]);
            }
            write_frame(&mut client, 6, 0, 0, b"window!!");
            let mut connection_credit = 0;
            loop {
                let (kind, flags, id, payload) = read_frame(&mut client);
                if kind == 6 {
                    assert_eq!((flags, id, payload), (1, 0, b"window!!".to_vec()));
                    break;
                }
                assert_eq!(
                    (kind, id),
                    (8, 0),
                    "unconsumed data must not earn stream credit"
                );
                connection_credit += u32::from_be_bytes(payload.try_into().unwrap());
            }
            assert!(connection_credit >= 32_768);
            write_frame(&mut client, 1, 5, 3, &headers(3, "/fast", Some(0)));
            assert_response(&mut client, 3, b"0");
            assert!(!fixture.seen.contains(&Event::Chunk(1, 16_384)));

            fixture.gate.shutdown();
            loop {
                let (kind, _, id, payload) = read_frame(&mut client);
                assert_eq!(kind, 8);
                if id == 1 {
                    assert!(u32::from_be_bytes(payload.try_into().unwrap()) >= 4);
                    break;
                }
            }
            write_frame(&mut client, 0, 1, 1, b"tail");
            assert_response(&mut client, 1, b"65539");
        }
    }

    #[test]
    fn aggregate_upload_limit_only_promises_replay_before_application_processing() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for mode in 0..3 {
            for (streamed, validated, expected_reset) in
                [(true, false, 8), (false, true, 8), (false, false, 7)]
            {
                let mut settings = config().with_http2_max_buffered_request_bytes(8);
                if !streamed {
                    settings = settings.with_body_streaming_threshold(usize::MAX);
                }
                let validations = Arc::new(AtomicUsize::new(0));
                if validated {
                    let calls = Arc::clone(&validations);
                    settings = settings.with_pre_body_validator(fastapi_http::FnValidator::new(
                        "observe head",
                        move |_: &Request| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        },
                    ));
                }
                let mut fixture = Fixture::spawn(mode, settings, 128);
                let mut client = fixture.connect();
                write_frame(&mut client, 1, 4, 1, &headers(1, "/consume", None));
                if streamed {
                    fixture.await_event(Event::Started(1, true, None));
                    write_frame(&mut client, 0, 0, 1, b"seen");
                    fixture.await_event(Event::Chunk(1, 4));
                }
                write_frame(&mut client, 0, 1, 1, b"123456789");
                assert_reset(&mut client, 1, expected_reset);
                assert_eq!(validations.load(Ordering::SeqCst), usize::from(validated));
                if streamed {
                    fixture.assert_cancelled(1, false);
                } else {
                    assert!(fixture.events.try_iter().next().is_none());
                }
                write_frame(&mut client, 1, 5, 3, &headers(3, "/fast", Some(0)));
                assert_response(&mut client, 3, b"0");
            }
        }
    }

    #[test]
    fn consumed_chunks_release_the_aggregate_request_budget_before_response_completion() {
        for mode in 0..3 {
            let mut fixture =
                Fixture::spawn(mode, config().with_http2_max_buffered_request_bytes(8), 128);
            let mut client = fixture.connect();
            write_frame(&mut client, 1, 4, 1, &headers(1, "/consume", None));
            fixture.await_event(Event::Started(1, true, None));
            write_frame(&mut client, 0, 0, 1, b"12345678");
            fixture.await_event(Event::Chunk(1, 8));
            write_frame(&mut client, 1, 4, 3, &headers(3, "/consume", None));
            write_frame(&mut client, 0, 1, 3, b"abcdefgh");
            assert_response(&mut client, 3, b"8");
            write_frame(&mut client, 0, 1, 1, b"end");
            assert_response(&mut client, 1, b"11");
        }
    }

    #[test]
    fn padding_returns_receive_credit_without_consuming_the_application_budget() {
        for mode in 0..3 {
            let mut settings = config().with_http2_max_buffered_request_bytes(8);
            // POST /gated has 221 decoded field-list bytes, leaving eight for DATA.
            settings.parse_limits.max_request_size = 221 + 8;
            let mut fixture = Fixture::spawn(mode, settings, 8);
            let mut client = fixture.connect();
            write_frame(&mut client, 1, 4, 1, &headers(1, "/gated", None));
            fixture.await_event(Event::Started(1, true, None));
            let mut padding = [0; 256];
            padding[0] = 255;
            for _ in 0..128 {
                write_frame(&mut client, 0, 8, 1, &padding);
            }
            write_frame(&mut client, 6, 0, 0, b"padding!");
            let mut credit = [0_u32; 2];
            loop {
                let (kind, flags, id, payload) = read_frame(&mut client);
                if kind == 6 {
                    assert_eq!((flags, id, payload), (1, 0, b"padding!".to_vec()));
                    break;
                }
                assert_eq!(kind, 8);
                credit[usize::try_from(id).unwrap()] +=
                    u32::from_be_bytes(payload.try_into().unwrap());
            }
            assert_eq!(credit, [32_768, 32_768]);
            fixture.seen.extend(fixture.events.try_iter());
            assert!(
                !fixture
                    .seen
                    .iter()
                    .any(|event| matches!(event, Event::Chunk(1, _)))
            );
            write_frame(&mut client, 0, 1, 1, &[]);
            fixture.gate.shutdown();
            assert_response(&mut client, 1, b"0");
            fixture.await_event(Event::Finished(1, 0));
        }
    }

    #[test]
    fn streaming_length_and_body_limit_failures_reset_only_the_affected_request() {
        for mode in 0..3 {
            for (length, payload, code) in [
                (Some(6), b"short".as_slice(), 1),
                (Some(4), b"long!".as_slice(), 1),
                (None, b"123456789".as_slice(), 1),
            ] {
                let mut settings = config().with_body_streaming_threshold(0);
                // POST /consume costs 223 bytes; a single-digit Content-Length
                // field adds 47. Keep the original eight-byte upload budget.
                settings.parse_limits.max_request_size =
                    223 + usize::from(length.is_some()) * 47 + 8;
                let mut fixture = Fixture::spawn(mode, settings, 8);
                let mut client = fixture.connect();
                write_frame(&mut client, 1, 4, 1, &headers(1, "/consume", length));
                fixture.await_event(Event::Started(1, true, length));
                write_frame(&mut client, 0, 1, 1, payload);
                assert_reset(&mut client, 1, code);
                fixture.assert_cancelled(1, false);
                write_frame(&mut client, 1, 5, 3, &headers(3, "/fast", None));
                assert_response(&mut client, 3, b"0");
            }
        }
    }

    #[test]
    fn total_request_budget_includes_trailers_after_progressive_consumption() {
        for mode in 0..3 {
            let mut settings = config().with_body_streaming_threshold(0);
            // POST /consume: 223; four DATA bytes; x-proof: shared: 45.
            settings.parse_limits.max_request_size = 272;
            let mut fixture = Fixture::spawn(mode, settings, 128);
            let mut client = fixture.connect();
            write_frame(&mut client, 1, 4, 1, &headers(1, "/consume", None));
            fixture.await_event(Event::Started(1, true, None));
            write_frame(&mut client, 0, 0, 1, b"data");
            fixture.await_event(Event::Chunk(1, 4));
            // The one-byte longer trailer exceeds the complete request budget
            // even though all DATA has left the connection's retained queue.
            write_frame(&mut client, 1, 5, 1, b"\x40\x07x-proof\x07shared!");
            assert_reset(&mut client, 1, 0xb);
            fixture.assert_cancelled(1, false);

            write_frame(&mut client, 1, 5, 3, &headers(3, "/fast", Some(0)));
            assert_response(&mut client, 3, b"0");
            write_frame(&mut client, 1, 4, 5, &headers(5, "/consume", None));
            fixture.await_event(Event::Started(5, true, None));
            write_frame(&mut client, 0, 0, 5, b"data");
            fixture.await_event(Event::Chunk(5, 4));
            write_frame(&mut client, 1, 5, 5, b"\x40\x07x-proof\x06shared");
            assert_response(&mut client, 5, b"4:shared");
            fixture.await_event(Event::Finished(5, 4));
        }
    }

    #[test]
    fn request_trailers_finish_streaming_and_preserve_compression_state() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, config(), 128);
            let mut client = fixture.connect();
            write_frame(&mut client, 1, 4, 1, &headers(1, "/consume", None));
            fixture.await_event(Event::Started(1, true, None));
            write_frame(&mut client, 0, 0, 1, b"data");
            fixture.await_event(Event::Chunk(1, 4));
            // Literal with incremental indexing: x-proof: retained.
            write_frame(&mut client, 1, 5, 1, b"\x40\x07x-proof\x08retained");
            assert_response(&mut client, 1, b"4:retained");
            let mut next = headers(3, "/fast", Some(0));
            next.push(0xbe); // The trailer's dynamic table entry must survive.
            write_frame(&mut client, 1, 5, 3, &next);
            assert_response(&mut client, 3, b"0");
        }
    }

    #[test]
    fn early_response_revokes_upload_and_late_frames_cannot_restart_its_finalizer() {
        for mode in 0..3 {
            let mut fixture = Fixture::spawn(mode, config(), 128);
            let mut client = fixture.connect();
            write_frame(&mut client, 1, 4, 1, &headers(1, "/early", None));
            fixture.await_event(Event::Started(1, true, None));
            assert_response(&mut client, 1, b"early");
            assert_reset(&mut client, 1, 0);
            fixture.await_event(Event::Revoked(1, true));

            // These frames were in flight when the client received NO_ERROR.
            // The first request remains in its gated finalizer throughout.
            write_frame(&mut client, 0, 0, 1, b"late body");
            write_frame(&mut client, 1, 5, 1, b"\x40\x07x-proof\x08retained");
            let mut next = headers(3, "/fast", Some(0));
            next.push(0xbe);
            write_frame(&mut client, 1, 5, 3, &next);
            assert_response(&mut client, 3, b"0");
            fixture.gate.shutdown();
            fixture.await_event(Event::Cleaned(1));
            fixture.seen.extend(fixture.events.try_iter());
            for event in [
                Event::Started(1, true, None),
                Event::Background(1),
                Event::Cleaned(1),
            ] {
                assert_eq!(
                    fixture.seen.iter().filter(|seen| **seen == event).count(),
                    1
                );
            }
        }
    }

    #[test]
    fn reset_deadline_and_shutdown_revoke_escaped_input_before_cleanup() {
        for mode in 0..3 {
            for reason in ["reset", "deadline", "shutdown"] {
                let mut fixture = Fixture::spawn(
                    mode,
                    config().with_request_read_timeout(Duration::from_millis(300)),
                    128,
                );
                let mut client = fixture.connect();
                let started = Instant::now();
                write_frame(&mut client, 1, 4, 1, &headers(1, "/retain", None));
                fixture.await_event(Event::Started(1, true, None));
                write_frame(&mut client, 0, 0, 1, b"unread");
                match reason {
                    "reset" => write_frame(&mut client, 3, 0, 1, &rst_stream_payload(8)),
                    "deadline" => {
                        assert_reset(&mut client, 1, 8);
                        assert!(started.elapsed() >= Duration::from_millis(150));
                        assert!(started.elapsed() < Duration::from_secs(2));
                    }
                    "shutdown" => {
                        fixture.server.shutdown();
                        assert_eq!(
                            fixture
                                .finished
                                .recv_timeout(Duration::from_secs(3))
                                .unwrap(),
                            0
                        );
                    }
                    _ => unreachable!(),
                }
                fixture.assert_cancelled(1, true);
                if reason != "shutdown" {
                    write_frame(&mut client, 1, 5, 3, &headers(3, "/fast", Some(0)));
                    assert_response(&mut client, 3, b"0");
                }
            }
        }
    }

    #[test]
    fn known_small_bodies_and_explicit_buffering_wait_for_the_complete_upload() {
        for mode in 0..3 {
            for (threshold, length) in [(65_536, Some(4)), (usize::MAX, None)] {
                let mut fixture =
                    Fixture::spawn(mode, config().with_body_streaming_threshold(threshold), 128);
                let mut client = fixture.connect();
                write_frame(&mut client, 1, 4, 1, &headers(1, "/consume", length));
                write_frame(&mut client, 0, 0, 1, b"ab");
                write_frame(&mut client, 6, 0, 0, b"buffered");
                assert_eq!(read_frame(&mut client), (6, 1, 0, b"buffered".to_vec()));
                assert!(
                    fixture.events.try_iter().next().is_none(),
                    "buffered handler ran before END_STREAM"
                );
                write_frame(&mut client, 0, 1, 1, b"cd");
                assert_response(&mut client, 1, b"4");
                fixture.await_event(Event::Started(1, false, Some(4)));
            }
        }
    }
}
