# Security

Secure your fastapi_rust application with built-in middleware and best practices.

## Security Headers

Add security headers to all responses:

```rust
use fastapi::core::{SecurityHeaders, SecurityHeadersConfig, XFrameOptions, ReferrerPolicy};

// Default security headers
let app = App::builder()
    .middleware(SecurityHeaders::new())
    .build();

// Strict configuration
let app = App::builder()
    .middleware(SecurityHeaders::strict())
    .build();

// Custom configuration
let config = SecurityHeadersConfig::new()
    .x_frame_options(XFrameOptions::Deny)
    .referrer_policy(ReferrerPolicy::StrictOrigin)
    .content_security_policy("default-src 'self'")
    .hsts(31536000, true, false);  // 1 year, includeSubDomains, no preload

let app = App::builder()
    .middleware(SecurityHeaders::with_config(config))
    .build();
```

### Default Headers

| Header | Default Value |
|--------|--------------|
| X-Content-Type-Options | nosniff |
| X-Frame-Options | DENY |
| X-XSS-Protection | 0 |
| Referrer-Policy | strict-origin-when-cross-origin |

### Optional Headers

Configure these for production:

| Header | Purpose |
|--------|---------|
| Content-Security-Policy | Control resource loading |
| Strict-Transport-Security | Force HTTPS |
| Permissions-Policy | Control browser features |

## CORS

Configure Cross-Origin Resource Sharing:

```rust
use fastapi::core::{Cors, CorsConfig};

// Development: Allow all
let app = App::builder()
    .middleware(Cors::permissive())
    .build();

// Production: Specific origins
let config = CorsConfig::new()
    .allow_origins(vec![
        "https://example.com".into(),
        "https://app.example.com".into(),
    ])
    .allow_methods(vec![
        "GET".into(),
        "POST".into(),
        "PUT".into(),
        "DELETE".into(),
    ])
    .allow_headers(vec![
        "Content-Type".into(),
        "Authorization".into(),
    ])
    .allow_credentials(true)
    .max_age(3600);

let app = App::builder()
    .middleware(Cors::new(config))
    .build();
```

## Complete, Unambiguous Credentials

Built-in authentication extractors require exactly one credential from their
configured source. `BasicAuth`, `BearerToken`, both OAuth2 Bearer extractors,
`OpenIdConnect`, and `DigestAuth` reject multiple original `Authorization` fields
with HTTP 400 and a typed `DuplicateHeader` error. Identical repeated values are
also rejected. No authentication challenge is emitted for this malformed
request. This policy is consistent across the native HTTP/1 and HTTP/2 servers
and `TestClient`, even when their scalar header views combine values differently.

`Authorization` contains a single credential under
[RFC 9110 section 11.6.2](https://www.rfc-editor.org/rfc/rfc9110.html#section-11.6.2).
Basic and Bearer extraction consumes the complete field: an extra word, a
comma-separated second credential, an embedded control character, or invalid
token punctuation is rejected instead of authenticating a valid prefix. Bearer
credentials follow [RFC 6750 section 2.1](https://www.rfc-editor.org/rfc/rfc6750.html#section-2.1),
including one or more spaces after the case-insensitive scheme and padding only
at the end of the token. Basic credentials use canonical
[RFC 4648 Base64](https://www.rfc-editor.org/rfc/rfc4648.html#section-4): complete
quartets, the correct number of padding characters, and zero unused padding
bits. A trailing partial sextet cannot silently disappear during decoding.
Decoded Basic usernames and passwords reject ASCII control characters while
preserving UTF-8 and colons within the password. Malformed single credentials retain their existing
HTTP 401 responses. A single Digest field can still contain its ordinary comma
separated parameters; `OpenIdConnect` still returns one complete header verbatim
for application validation.

`ApiKey` applies the same single-value rule to its configured header, decoded
query parameter, or cookie name. Repeated selected keys return HTTP 400 with
`ApiKeyErrorKind::Duplicate`. Cookie lookup examines every original `Cookie`
field, so a unique key remains available when an unrelated cookie is sent in
another field. Repetition of unrelated query parameters or cookie names is
allowed.

Wrapping an extractor in `Option` preserves these errors. An absent credential
can still become `None`, and an optional scheme-specific extractor can still
decline one different authentication scheme. Two competing credentials cannot
be treated as anonymous input or select whichever identity happens to be last.
Applications must still validate the extracted credential and authorize access.

## OAuth2 Password Forms

Token endpoints can extract URL-encoded OAuth2 password credentials directly:

```rust
use fastapi_rust::prelude::*;

#[post("/token")]
async fn token(form: OAuth2PasswordRequestFormStrict) -> Result<Json<String>, HttpError> {
    // Authenticate form.username and form.password, authorize form.scopes,
    // and issue a token using the application's authentication service.
    let _credentials = form;
    Err(HttpError::unauthorized())
}

let app = App::builder()
    .openapi(fastapi_rust::OpenApiConfig::new())
    .route_entry(token_route())
    .build();
```

Both form extractors require `username` and `password` fields. They expose the
submitted `grant_type`, a vector of whitespace-separated `scopes`, and optional
`client_id` and `client_secret`. The request uses a single string field named
`scope`; URL decoding runs once through the ordinary form parser.

| Extractor | `grant_type` |
|---|---|
| `OAuth2PasswordRequestForm` | Optional; when supplied, must equal `password`. |
| `OAuth2PasswordRequestFormStrict` | Required and must equal `password`. |

For example, a strict request body is:

```text
grant_type=password&username=ada&password=opaque&scope=read+write
```

Use `Content-Type: application/x-www-form-urlencoded`. Missing fields and invalid
grant types produce structured 422 errors located under `body`. Media-type errors
and configured request-body limits follow ordinary `Form<T>` behavior. Debug
formatting redacts passwords and client secrets.

Route macros recognize these extractors, including qualified names and optional
wrappers, and describe the form fields and requiredness in the served OpenAPI
document. As with ordinary typed forms, aliases that hide the extractor name
need explicit route metadata. The framework extracts credentials; the
application authenticates them, authorizes scopes, and issues tokens.

## HTTP Digest Request Binding

Use `fastapi_rust::core::DigestAuth` as a typed handler parameter to extract Digest
credentials. To enforce the request binding required by
[RFC 7616 section 3.4.6](https://www.rfc-editor.org/rfc/rfc7616.html#section-3.4.6),
the extractor requires exact agreement between the header's `uri` and the
original encoded request target. This implementation preserves percent escapes,
query ordering, repeated query parameters, and an explicitly empty query. A
target ending in `?` differs from one without it.

A mismatch returns a typed `DigestAuthErrorKind::RequestTargetMismatch` with
HTTP 400. Missing original-target metadata returns
`DigestAuthErrorKind::MissingRequestTarget`, also with HTTP 400. Neither response
issues an authentication challenge. Missing or malformed Digest credentials keep
their existing HTTP 401 behavior. `Option<DigestAuth>` allows absent credentials
or another authentication scheme, while supplied Digest target errors remain
terminal failures.

The bundled HTTP/1 and HTTP/2 servers and `TestClient` preserve the original
target. Mounted applications compare the full public target, including mount
prefixes, even though their routing path has been decoded and shortened. Custom
transports should construct requests with `Request::from_target`, or explicitly
preserve the parser's original target with `Request::set_raw_target`.
`Request::new` accepts an already-decoded routing path and does not provide this
metadata automatically.

Reverse proxies must preserve the authenticated path and query when forwarding
requests to the built-in extractor. A proxy rewrite can make a legitimate
client's Digest URI differ from the received target and be rejected. Forwarding
headers do not establish target identity, and these APIs never reconstruct it
from a decoded or mounted routing path.

Credential verification remains explicit:

| API | Checks provided |
|---|---|
| `DigestAuth::from_request` | Parses credentials and checks their URI against the original request target. |
| `DigestAuth::parse` | Parses one header value without request binding or credential verification. |
| `DigestAuth::verify_for_request` | Checks the original target, derives the actual request method, and verifies the response against the supplied realm, nonce and password. |
| `DigestAuth::verify` / `verify_for_challenge` | Lower-level checks using the method supplied by the caller and the URI stored in the credentials; callers must establish request binding themselves. |

Prefer `verify_for_request(&request, realm, issued_nonce, password)` when working
with manually parsed credentials or custom authentication middleware. It shares
the extractor's target check and returns `Ok(false)` for an incorrect password,
method or supplied challenge. Target-binding errors remain typed errors that
convert to HTTP 400.

The application must issue challenges, validate nonce freshness, enforce nonce
counts or another replay policy, and authorize the authenticated user. Matching
a supplied nonce alone does not provide replay protection. These responsibilities
also apply after `verify_for_request` returns `Ok(true)`.

## Authentication Middleware

Use the built-in extractor inside custom middleware so malformed or ambiguous
credentials receive the same rejections as typed handlers:

```rust
use fastapi_rust::core::{BoxFuture, ControlFlow, Middleware, constant_time_eq};
use fastapi_rust::prelude::*;

struct ApiKeyAuth {
    expected_key: String,
}

impl Middleware for ApiKeyAuth {
    fn name(&self) -> &'static str { "ApiKeyAuth" }

    fn before<'a>(
        &'a self,
        ctx: &'a RequestContext,
        req: &'a mut Request,
    ) -> BoxFuture<'a, ControlFlow> {
        Box::pin(async move {
            match ApiKey::from_request(ctx, req).await {
                Ok(key) if constant_time_eq(key.key.as_bytes(), self.expected_key.as_bytes()) => {
                    ControlFlow::Continue
                }
                Ok(_) => ControlFlow::Break(HttpError::unauthorized().into_response()),
                Err(error) => ControlFlow::Break(error.into_response()),
            }
        })
    }
}

let app = App::builder()
    .middleware(ApiKeyAuth { expected_key: "secret".into() })
    .build();
```

## Best Practices

### 1. Always Use HTTPS in Production

```rust
// Add HSTS header
let config = SecurityHeadersConfig::new()
    .hsts(31536000, true, true);  // 1 year, subdomains, preload
```

### 2. Validate All Input

```rust
fn handler(ctx: &RequestContext, req: &mut Request) -> ... {
    // Validate before processing
    let body = req.body();
    if body.len() > MAX_BODY_SIZE {
        return Response::with_status(StatusCode::PAYLOAD_TOO_LARGE);
    }
    // Continue processing
}
```

### 3. Use Specific CORS Origins

```rust
// Good: Specific origins
.allow_origins(vec!["https://myapp.com".into()])

// Avoid in production: Allow all
.allow_origins(vec!["*".into()])
```

### 4. Don't Expose Internal Errors

```rust
// Good: Generic message
HttpError::internal("An error occurred")

// Bad: Expose details
HttpError::internal(&format!("Database error: {}", db_error))
```

### 5. Use Request IDs for Tracing

```rust
let app = App::builder()
    .middleware(RequestIdMiddleware::new())
    .middleware(AuthMiddleware::new())
    .build();

// Auth middleware can log request IDs for audit trails
```

## CSRF Protection and Token Rotation

`CsrfMiddleware` implements double-submit validation for cookie-authenticated
applications. Safe requests receive a cryptographically generated `csrf_token`
cookie when no nonempty token exists. Before a state-changing request reaches its
handler, the middleware compares that cookie with the `x-csrf-token` header using
constant-time comparison. Missing, mismatched, or ambiguous tokens produce 403.
Duplicate occurrences of the configured cookie are rejected, including duplicates
inside one Cookie field; separate Cookie fields with distinct names are supported.

```rust
use fastapi_rust::prelude::*;
use fastapi_rust::middleware::{CsrfConfig, CsrfMiddleware};

let app = App::builder()
    .middleware(CsrfMiddleware::with_config(
        CsrfConfig::new().rotate_token(true),
    ))
    // Register the application's routes here.
    .build();
```

Rotation defaults to off. With `rotate_token(true)`, every accepted request gets
a fresh token, including POST, PUT, PATCH, and DELETE. Unsafe requests first
validate their incoming token; requests rejected by CSRF validation do not
receive a replacement cookie. The handler can read the replacement from
`request.get_extension::<fastapi_rust::middleware::CsrfToken>()`, and the response
sets that same value in the cookie. Other application cookies are preserved.

Nested policies with the same cookie name share the issued token. Rotation
requested by either policy is preserved, and `Secure` remains enabled if either
policy requires it. A rejection by any CSRF policy cancels all pending CSRF
cookies and removes the public token extension. Policies with distinct cookie
names retain separate response cookies; the public `CsrfToken` extension contains
the token from the innermost accepted policy.

Browser clients should read the current cookie before each state-changing request
and send it in the configured header. After rotation, submitting an older header
with the new cookie fails validation. Rotation can invalidate other open forms and
concurrent requests, so leave it disabled when a stable per-browser token better
fits the application. Double-submit validation remains stateless: rotation does
not revoke an old matching header-and-cookie pair on the server.

Issued cookies use `Path=/; SameSite=Strict; Secure` by default. They intentionally
omit `HttpOnly` so browser JavaScript can copy the token into the header. Use
`production(false)` only for development over plain HTTP. `CsrfMode::HeaderOnly`
checks for a single nonempty custom header; it does not compare a token with a
cookie or an application session.

## Not Built In Yet (Or App-Specific)

- OAuth2/JWT validation logic is application-specific (extractors provide credentials, apps validate)
- Rate limiting support depends on which middleware you enable/configure (and is still being expanded)

## Next Steps

- [Middleware](middleware.md) - Build security middleware
- [Error Handling](error-handling.md) - Secure error responses
