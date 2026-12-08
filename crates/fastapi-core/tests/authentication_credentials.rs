//! Authentication must consume one complete credential independently of a
//! transport's last-value or combined scalar header representation.

use fastapi_core::digest::{DigestAuth, DigestAuthErrorKind};
use fastapi_core::extract::{
    ApiKey, ApiKeyConfig, ApiKeyErrorKind, BasicAuth, BasicAuthErrorKind, BearerToken,
    BearerTokenErrorKind, OAuth2AuthorizationCodeBearer, OAuth2BearerErrorKind,
    OAuth2PasswordBearer, OpenIdConnect, OpenIdConnectError,
};
use fastapi_core::{FromRequest, IntoResponse, Method, Request, RequestContext, StatusCode};
use futures_executor::block_on;

const BASIC: &[u8] = b"Basic dXNlcjpwYXNz";
const BEARER: &[u8] = b"Bearer access-token";
const DIGEST: &[u8] = br#"Digest username="user", nonce="nonce", uri="/credential", response="00000000000000000000000000000000""#;

fn request(fields: &[&[u8]], combined: bool) -> Request {
    let mut request = Request::new(Method::Get, "/credential");
    request.set_raw_target("/credential");
    for field in fields {
        if combined {
            request
                .headers_mut()
                .append_with_separator("Authorization", field.to_vec(), b", ");
        } else {
            request
                .headers_mut()
                .append("aUtHoRiZaTiOn", field.to_vec());
        }
    }
    request
}

fn assert_duplicate<T: FromRequest>(
    request: &mut Request,
    is_duplicate: &impl Fn(&T::Error) -> bool,
) {
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    let required = block_on(T::from_request(&ctx, request))
        .err()
        .expect("required authentication must reject duplicate credentials");
    assert!(is_duplicate(&required));
    assert!(!T::is_missing(&required));
    let optional = block_on(Option::<T>::from_request(&ctx, request))
        .err()
        .expect("optional authentication must preserve ambiguous-credential errors");
    assert!(is_duplicate(&optional));
    for error in [required, optional] {
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(
            response
                .headers()
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("www-authenticate"))
        );
    }
}

fn duplicate_authorization_matrix<T: FromRequest>(
    credential: &[u8],
    is_duplicate: impl Fn(&T::Error) -> bool,
) {
    // Include identical credentials, another valid scheme in either position,
    // and malformed occurrences that a last-value lookup used to discard.
    for other in [credential, BASIC, BEARER, DIGEST, b"", b"\xff"] {
        for fields in [[credential, other], [other, credential]] {
            for combined in [false, true] {
                let mut request = request(&fields, combined);
                assert_duplicate::<T>(&mut request, &is_duplicate);
                assert_eq!(request.headers().get_all("authorization").count(), 2);
            }
        }
    }
}

#[test]
fn basic_rejects_duplicate_original_fields_before_optional_scheme_selection() {
    duplicate_authorization_matrix::<BasicAuth>(BASIC, |error| {
        error.kind == BasicAuthErrorKind::DuplicateHeader
    });
}

#[test]
fn bearer_rejects_duplicate_original_fields_before_optional_scheme_selection() {
    duplicate_authorization_matrix::<BearerToken>(BEARER, |error| {
        error.kind == BearerTokenErrorKind::DuplicateHeader
    });
}

#[test]
fn oauth2_password_rejects_duplicate_original_fields() {
    duplicate_authorization_matrix::<OAuth2PasswordBearer>(BEARER, |error| {
        error.kind == OAuth2BearerErrorKind::DuplicateHeader
    });
}

#[test]
fn oauth2_code_rejects_duplicate_original_fields() {
    duplicate_authorization_matrix::<OAuth2AuthorizationCodeBearer>(BEARER, |error| {
        error.kind == OAuth2BearerErrorKind::DuplicateHeader
    });
}

#[test]
fn openid_rejects_duplicate_original_fields() {
    duplicate_authorization_matrix::<OpenIdConnect>(BEARER, |error| {
        *error == OpenIdConnectError::DuplicateHeader
    });
}

#[test]
fn digest_rejects_duplicate_fields_but_keeps_single_field_parameters() {
    duplicate_authorization_matrix::<DigestAuth>(DIGEST, |error| {
        error.kind == DigestAuthErrorKind::DuplicateHeader
    });
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    let credential = block_on(DigestAuth::from_request(
        &ctx,
        &mut request(&[DIGEST], false),
    ))
    .unwrap();
    assert_eq!(credential.username, "user");
    assert_eq!(credential.uri, "/credential");
}

#[test]
fn basic_consumes_complete_single_field_credentials() {
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    for header in [
        "Basic dXNlcjpwYXNz trailing",
        "Basic dXNlcjpwYXNz, Basic ZGlmZmVyZW50OnBhc3M=",
        "Basic dXNlcjpwYXNz\ttrailing",
        "Basic\tdXNlcjpwYXNz",
        "Basic dXNlcjpwYXNz\u{a0}",
        "Basic dXNlcjpwYXNz\n",
    ] {
        let mut request = request(&[header.as_bytes()], false);
        let error = block_on(Option::<BasicAuth>::from_request(&ctx, &mut request))
            .expect_err("malformed Basic credentials cannot become a valid prefix");
        assert_eq!(error.into_response().status(), StatusCode::UNAUTHORIZED);
    }
    for header in [
        "Basic dXNlcjpwYXNz",
        "basic   dXNlcjpwYXNz",
        " \tBASIC dXNlcjpwYXNz\t ",
    ] {
        let credential = block_on(BasicAuth::from_request(
            &ctx,
            &mut request(&[header.as_bytes()], false),
        ))
        .unwrap();
        assert_eq!(credential.username, "user");
        assert_eq!(credential.password, "pass");
    }
}

#[test]
fn basic_requires_exact_base64_padding_and_zero_unused_bits() {
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    for encoded in [
        "dXNlcjpwYXNzA", // Trailing sextet used to be silently ignored.
        "dXNlcjpwYXNz=", // Full quartets cannot have padding.
        "dXNlcjpwYXNz====",
        "dXNlcjo", // A partial quartet requires exact padding.
        "dXNlcjo==",
        "Og",
        "Og=",
        "Og===",
        "On==",          // Nonzero four pad bits decode to the same colon as Og==.
        "OmF=",          // Nonzero two pad bits decode to the same :a as OmE=.
        "dXNl=cjpwYXNz", // Embedded padding is not a separator.
    ] {
        let header = format!("Basic {encoded}");
        let error = block_on(Option::<BasicAuth>::from_request(
            &ctx,
            &mut request(&[header.as_bytes()], false),
        ))
        .expect_err("noncanonical base64 must not become a valid credential");
        assert_eq!(error.kind, BasicAuthErrorKind::InvalidFormat);
        assert_eq!(error.into_response().status(), StatusCode::UNAUTHORIZED);
    }
    for (encoded, username, password) in [
        ("dXNlcjpwYXNz", "user", "pass"),
        ("dXNlcjo=", "user", ""),
        ("Og==", "", ""),
        ("OmE=", "", "a"),
        ("dXNlcjpwYTpzcw==", "user", "pa:ss"),
        ("dGVzdDoxMjPCow==", "test", "123£"), // RFC 7617 UTF-8 vector.
    ] {
        let header = format!("Basic {encoded}");
        let credential = block_on(BasicAuth::from_request(
            &ctx,
            &mut request(&[header.as_bytes()], false),
        ))
        .unwrap();
        assert_eq!(credential.username, username);
        assert_eq!(credential.password, password);
    }
}

#[test]
fn basic_rejects_encoded_control_characters_in_username_or_password() {
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    for encoded in [
        "dXNlcjoAcGFzcw==", // user:\0pass
        "dXMNZXI6cGFzcw==", // us\rer:pass
        "dXNlcjpwYQpzcw==", // user:pa\nss
        "dXNlcjoJcGFzcw==", // user:\tpass
        "dXNlcjpwYX9zcw==", // user:pa\x7fss
    ] {
        let header = format!("Basic {encoded}");
        let error = block_on(Option::<BasicAuth>::from_request(
            &ctx,
            &mut request(&[header.as_bytes()], false),
        ))
        .expect_err("encoded control characters are invalid Basic credentials");
        assert_eq!(error.kind, BasicAuthErrorKind::InvalidFormat);
    }
}

fn assert_bearer_grammar<T: FromRequest>() {
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    for header in [
        "Bearer access-token trailing",
        "Bearer access-token, Bearer other-token",
        "Bearer access-token\ttrailing",
        "Bearer access-token\u{a0}",
        "Bearer access-token\n",
        "Bearer\taccess-token",
        "Bearer token=padding-in-the-middle",
        "Bearer =",
        "Bearer token:secret",
        "Bearer \"access-token\"",
    ] {
        let mut request = request(&[header.as_bytes()], false);
        let error = block_on(Option::<T>::from_request(&ctx, &mut request))
            .err()
            .expect("malformed Bearer credentials cannot become a valid prefix");
        assert_eq!(error.into_response().status(), StatusCode::UNAUTHORIZED);
    }
    for header in [
        "Bearer access-token",
        "bearer   AZaz09-._~+/==",
        "\tBearer eyJhbGciOiJIUzI1NiJ9.payload.signature \t",
    ] {
        assert!(
            block_on(T::from_request(
                &ctx,
                &mut request(&[header.as_bytes()], false),
            ))
            .is_ok()
        );
    }
}

#[test]
fn bearer_and_both_oauth2_flows_share_complete_token_grammar() {
    assert_bearer_grammar::<BearerToken>();
    assert_bearer_grammar::<OAuth2PasswordBearer>();
    assert_bearer_grammar::<OAuth2AuthorizationCodeBearer>();
}

#[test]
fn optional_auth_still_accepts_missing_and_one_other_valid_scheme() {
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    let mut missing = request(&[], false);
    assert!(
        block_on(Option::<BasicAuth>::from_request(&ctx, &mut missing))
            .unwrap()
            .is_none()
    );
    assert!(
        block_on(Option::<BearerToken>::from_request(&ctx, &mut missing))
            .unwrap()
            .is_none()
    );
    assert!(
        block_on(Option::<BasicAuth>::from_request(
            &ctx,
            &mut request(&[BEARER], false),
        ))
        .unwrap()
        .is_none()
    );
    assert!(
        block_on(Option::<BearerToken>::from_request(
            &ctx,
            &mut request(&[BASIC], false),
        ))
        .unwrap()
        .is_none()
    );
    let openid = block_on(OpenIdConnect::from_request(
        &ctx,
        &mut request(&[DIGEST], false),
    ))
    .unwrap();
    assert_eq!(openid.authorization.as_bytes(), DIGEST);
}

#[test]
fn api_keys_reject_duplicate_configured_header_fields() {
    for name in ["X-API-Key", "Authorization"] {
        for combined in [false, true] {
            for other in [b"secret".as_slice(), b"different", b""] {
                let mut request = request(&[], false);
                request.insert_extension(ApiKeyConfig::header(name));
                request.headers_mut().append(name, b"secret".to_vec());
                if combined {
                    request
                        .headers_mut()
                        .append_with_separator(name, other.to_vec(), b", ");
                } else {
                    request.headers_mut().append(name, other.to_vec());
                }
                assert_duplicate::<ApiKey>(&mut request, &|error| {
                    error.kind == ApiKeyErrorKind::Duplicate
                });
            }
        }
    }
}

#[test]
fn api_keys_reject_repeated_decoded_query_names() {
    for query in [
        "api_key=secret&api_key=different",
        "api_key=secret&api_key=secret",
        "api_key=secret&%61pi_key=different",
        "api_key=&api_key=secret",
    ] {
        let mut request = request(&[], false);
        request.insert_extension(ApiKeyConfig::query("api_key"));
        request.set_query(Some(query.to_owned()));
        assert_duplicate::<ApiKey>(&mut request, &|error| {
            error.kind == ApiKeyErrorKind::Duplicate
        });
    }
}

#[test]
fn api_keys_reject_cookie_duplicates_within_and_across_original_fields() {
    for combined in [false, true] {
        for cookies in [
            vec!["session=secret; session=different"],
            vec!["session=secret", "session=different"],
            vec!["session=secret", "session=secret"],
            vec!["session=", "session=secret"],
        ] {
            let mut request = request(&[], false);
            request.insert_extension(ApiKeyConfig::cookie("session"));
            for cookie in cookies {
                if combined {
                    request.headers_mut().append_with_separator(
                        "cookie",
                        cookie.as_bytes().to_vec(),
                        b"; ",
                    );
                } else {
                    request
                        .headers_mut()
                        .append("cookie", cookie.as_bytes().to_vec());
                }
            }
            assert_duplicate::<ApiKey>(&mut request, &|error| {
                error.kind == ApiKeyErrorKind::Duplicate
            });
        }
    }
}

#[test]
fn api_keys_find_unique_cookie_in_any_field_and_ignore_unrelated_repetition() {
    let ctx = RequestContext::new(asupersync::Cx::for_testing(), 1);
    for cookies in [
        ["session=secret", "theme=dark; theme=light"],
        ["theme=dark; theme=light", "session=secret"],
    ] {
        let mut request = request(&[], false);
        request.insert_extension(ApiKeyConfig::cookie("session"));
        for cookie in cookies {
            request
                .headers_mut()
                .append("cookie", cookie.as_bytes().to_vec());
        }
        let key = block_on(ApiKey::from_request(&ctx, &mut request)).unwrap();
        assert_eq!(key.key, "secret");
    }
    let mut request = request(&[], false);
    request.insert_extension(ApiKeyConfig::query("api_key"));
    request.set_query(Some("tag=one&api_key=secret&tag=two".to_owned()));
    let key = block_on(ApiKey::from_request(&ctx, &mut request)).unwrap();
    assert_eq!(key.key, "secret");
}
