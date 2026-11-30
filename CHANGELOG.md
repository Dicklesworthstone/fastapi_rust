# Changelog

All notable changes to [fastapi_rust](https://github.com/Dicklesworthstone/fastapi_rust) are documented here.

This project is a Rust web framework inspired by Python's [FastAPI](https://fastapi.tiangolo.com/), built on [asupersync](https://github.com/Dicklesworthstone/asupersync) for structured concurrency. The workspace contains 8 crates: `fastapi-rust` (facade, in `crates/fastapi`), `fastapi-core`, `fastapi-http`, `fastapi-router`, `fastapi-macros`, `fastapi-openapi`, `fastapi-types`, and `fastapi-output`.

Commit links point to `https://github.com/Dicklesworthstone/fastapi_rust/commit/<hash>`.

Scope window: first commit (2026-01-17) through v0.6.0 (2026-11-22).

Sources: git history and tags on `main`, GitHub Releases, and the crates.io
version list for `fastapi-rust`. Dates are the local commit/tag dates; crates.io
shows the same publishes in UTC (which can be one day later).

## Version Timeline

| Version | Date | Git tag | GitHub Release | crates.io | Notes |
|---------|------|---------|----------------|-----------|-------|
| 0.6.0 | 2026-11-22 | [v0.6.0](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.6.0) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.6.0) | [yes](https://crates.io/crates/fastapi-rust/0.6.0) | asupersync 0.7 (breaking); HTTP/1.1 head admission, read deadlines, and opt-out h2c prior-knowledge; wired per-App exception handlers across macro/fluent routes and extractors; security/dependency refresh (0 audit vulns); release profile `opt-level = 3` + LTO |
| 0.5.0 | 2026-10-08 | [v0.5.0](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.5.0) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.5.0) | [yes](https://crates.io/crates/fastapi-rust/0.5.0) | asupersync 0.5 (breaking); typed OpenAPI schemas and security metadata; router backtracking; middleware short-circuit/fallback wrapping; dependency cleanup finalization |
| 0.4.4 | 2026-08-24 | [v0.4.4](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.4) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.4) | [yes](https://crates.io/crates/fastapi-rust/0.4.4) | futures-executor out of the normal dep graph (GH#31); builder metadata precedence |
| 0.4.3 | 2026-08-20 | [v0.4.3](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.3) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.3) | [yes](https://crates.io/crates/fastapi-rust/0.4.3) | macro route path works for facade consumers; Json responses; builder title/version |
| 0.4.2 | 2026-08-20 | [v0.4.2](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.2) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.2) | [yes](https://crates.io/crates/fastapi-rust/0.4.2) | real install.sh; stable-safe dependency snippets |
| 0.4.1 | 2026-08-20 | [v0.4.1](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.1) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.1) | [yes](https://crates.io/crates/fastapi-rust/0.4.1) | builds on stable 1.95; metadata/docs corrections |
| 0.4.0 | 2026-08-20 | [v0.4.0](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.0) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.4.0) | [yes](https://crates.io/crates/fastapi-rust/0.4.0) | asupersync ^0.4.9 |
| 0.3.1 | 2026-07-26 | no | no | [yes](https://crates.io/crates/fastapi-rust/0.3.1) | crates.io only |
| 0.3.0 | 2026-04-21 | [v0.3.0](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.3.0) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.3.0) | [yes](https://crates.io/crates/fastapi-rust/0.3.0) | asupersync 0.3.0 |
| 0.2.1 | 2026-03-22 | no | no | [yes](https://crates.io/crates/fastapi-rust/0.2.1) | crates.io only |
| 0.2.0 | 2026-02-15 | [v0.2.0](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.2.0) | [yes](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.2.0) | [yes](https://crates.io/crates/fastapi-rust/0.2.0) | |
| 0.1.1 / 0.1.0 | 2026-02-05 | no | no | [yes](https://crates.io/crates/fastapi-rust/0.1.1) | initial crates.io publish |

---

## [Unreleased]

- Validation patterns now use Rust's `regex` syntax at compile time and at
  request time. Each derive-generated field validator caches its compiled
  pattern. For ASCII-only digits use `[0-9]` (`\d` includes Unicode decimal
  digits). To match newlines with `.`, enable dot-all mode with `(?s)`.

## [v0.6.0] -- 2026-11-22

A breaking release moving the async runtime to **asupersync 0.7**, hardening
HTTP/1.1 head admission, request read deadlines, and HTTP/2 prior-knowledge
controls, wiring per-`App` registered exception handlers into macro/fluent
routes and extractors, and refreshing dependencies to zero `cargo audit`
vulnerabilities. Library crates: install from crates.io (`fastapi-rust = "0.6.0"`).

### Migrating from 0.5.x

- **asupersync 0.5 -> 0.7** ([d265d45](https://github.com/Dicklesworthstone/fastapi_rust/commit/d265d45),
  [e7cb834](https://github.com/Dicklesworthstone/fastapi_rust/commit/e7cb834)).
  Depend on `asupersync = { version = "0.7", default-features = false }` alongside
  `fastapi-rust = "0.6.0"`. MSRV remains Rust **1.95**.
- **`IntoResponse for Result<T, E>` requires `E: 'static`**
  ([3e87de2](https://github.com/Dicklesworthstone/fastapi_rust/commit/3e87de2)) so
  registered exception handlers can perform exact-type lookup on `Err(E)` via
  `IntoResponse::into_response_with_context`. All built-in error and extractor
  rejection types are already `'static`.

### Added and Fixed

- **Per-`App` exception handlers wired to route errors and extractor rejections**
  ([3e87de2](https://github.com/Dicklesworthstone/fastapi_rust/commit/3e87de2)):
  `App::handle` bridges `Arc<ExceptionHandlers>` into request extensions before
  middleware execution. Macro routes (`#[get]`, `#[post]`, etc.) and fluent
  routes (`AppBuilder::get`/`post`/..., `RouteEntry::new`) now dispatch
  `Result<T, E>` errors (including type aliases and `-> impl IntoResponse`) and
  outer `FromRequest::Error` rejections to exact-type registered handlers before
  middleware `after()` hooks and dependency cleanups run. Unregistered errors
  (including non-`Error` / non-`Sync` response-valued errors) retain their
  `IntoResponse` fallback, explicit `Response` values are never reinterpreted,
  and `Option<T>` extractors continue to swallow extraction failures as `None`.
- **HTTP/1.1 head admission, read deadlines, and protocol hardening**
  ([c0f054d](https://github.com/Dicklesworthstone/fastapi_rust/commit/c0f054d),
  [2498d3f](https://github.com/Dicklesworthstone/fastapi_rust/commit/2498d3f),
  [6d9b4ca](https://github.com/Dicklesworthstone/fastapi_rust/commit/6d9b4ca),
  [638b442](https://github.com/Dicklesworthstone/fastapi_rust/commit/638b442),
  [84fb342](https://github.com/Dicklesworthstone/fastapi_rust/commit/84fb342),
  [92a9dcd](https://github.com/Dicklesworthstone/fastapi_rust/commit/92a9dcd),
  [3e1f04f](https://github.com/Dicklesworthstone/fastapi_rust/commit/3e1f04f)):
  - Validate request heads before reading request bodies and gate `Expect: 100-continue`
    (ignoring `100-continue` on HTTP/1.0).
  - Bound total request-body reads and leading blank lines against the request
    read deadline, returning `408 Request Timeout` on expiry.
  - Answer every refused request cleanly, serve short requests whole, reject
    non-token HTTP methods, and allow servers to disable HTTP/2 prior-knowledge
    (`h2c`) negotiation (`ServerConfig::with_http2_prior_knowledge(false)`).
  - Extend real-TCP head admission coverage to `serve_on_app_concurrent`.
- **Installer and scaffolding fixes**
  ([d90732a](https://github.com/Dicklesworthstone/fastapi_rust/commit/d90732a)):
  `install.sh` now runs cleanly under stock macOS Bash 3.2 (guarding empty
  arrays under `set -u`) and scaffolds `fastapi-rust = "0.6.0"` with
  `asupersync = { version = "0.7", default-features = false }`.

### Dependencies, Security, and Build

- **Tokio-free lockfile policy enforced by test**
  ([da70f7f](https://github.com/Dicklesworthstone/fastapi_rust/commit/da70f7f)):
  Restored the held `wasm-bindgen-futures 0.4.78` family and added
  `crates/fastapi/tests/lock_policy.rs` so `tokio` cannot re-enter `Cargo.lock`.
- **Dependency and security refresh — 0 `cargo audit` vulnerabilities**
  ([08f7251](https://github.com/Dicklesworthstone/fastapi_rust/commit/08f7251),
  [0a18547](https://github.com/Dicklesworthstone/fastapi_rust/commit/0a18547),
  [d265d45](https://github.com/Dicklesworthstone/fastapi_rust/commit/d265d45),
  [e7cb834](https://github.com/Dicklesworthstone/fastapi_rust/commit/e7cb834)):
  Upgraded `asupersync` to 0.7.0, `rich_rust` to 0.2.4, `parking_lot` to 0.13.0,
  `proptest` to 1.12.0, `ctutils` to 0.4.8 (`RUSTSEC-2026-0385`), `pulldown-cmark`
  to 0.13.6 (`RUSTSEC-2026-0433`, `RUSTSEC-2026-0414`), `rustix` to 1.1.6
  (`RUSTSEC-2026-0486`), `serde_json` to 1.0.154, `flate2` to 1.1.11, `syn` to
  3.0.10, `regex` to 1.13.2, and `unicode-width` to 0.2.3. See `UPGRADE_LOG.md`.
- **Workspace release profile configured** (`opt-level = 3`, `lto = true`,
  `codegen-units = 1`, `strip = true`) with same-host A/B HTTP parser
  benchmarks verifying zero performance regressions vs `v0.5.0`.

## [v0.5.0] -- 2026-10-08

A breaking release: the runtime moves from asupersync 0.4 to 0.5, OpenAPI documents are
now built from typed route schemas, and several middleware and request-handling
behaviours changed. Library crates: install from crates.io (`fastapi-rust = "0.5.0"`);
prebuilt `.rlib` archives are no longer attached to the GitHub Release.

### Migrating from 0.4.x

- **asupersync 0.4 -> 0.5** ([fb15fa5](https://github.com/Dicklesworthstone/fastapi_rust/commit/fb15fa5)).
  Depend on `asupersync = { version = "0.5", default-features = false }` alongside
  `fastapi-rust = "0.5.0"`. Runtime types re-exported or accepted by fastapi (`Cx`,
  `Budget`, runtime builders) are the 0.5 types; follow asupersync's own 0.5 migration
  notes for code that uses the runtime directly.
- **Route macros require `JsonSchema` on documented types**
  ([1f24fb8](https://github.com/Dicklesworthstone/fastapi_rust/commit/1f24fb8),
  [b6486c8](https://github.com/Dicklesworthstone/fastapi_rust/commit/b6486c8)). Handler
  `Json<T>` bodies, `Json<T>` / `Result<Json<T>, E>` returns, `Query<T>`, each `Path<T>`
  element and `NamedHeader<T, N>` values must implement `JsonSchema`, whether or not
  OpenAPI serving is enabled. Add `#[derive(JsonSchema)]` (from `fastapi_rust`) next to
  `Deserialize`/`Serialize`. Foreign types without an impl (for example
  `Path<uuid::Uuid>`) need a local newtype that implements `JsonSchema`.
  A handler may declare at most one `Path` extractor.
- **Security requirements must name a registered scheme**
  ([69eb3ba](https://github.com/Dicklesworthstone/fastapi_rust/commit/69eb3ba)). With
  OpenAPI enabled, `AppBuilder::build()` panics when a route's
  `.security_scheme("name")` requirement has no definition. Register one on the route
  entry with `.security_scheme(name, fastapi_rust::openapi::SecurityScheme)` (or
  `OpenApiBuilder::security_scheme` for standalone documents); conflicting
  definitions of one name also panic. Built-in `BearerToken`, `BasicAuth` and
  `OAuth2PasswordBearer` extractors register their schemes automatically.
- **`fastapi-openapi` public types**: `Operation` gained `security` and `Components`
  gained `security_schemes` (struct literals must add them); `Schema` gained an
  `AnyOf` variant (exhaustive matches need a new arm); `OpenApiBuilder::add_route`
  returns `Option<&mut Operation>`; `Option<T>` and `nullable()` emit different schemas
  for non-primitive `T`; schema JSON uses `additionalProperties`, `minItems` and
  `maxItems`.
- **Middleware semantics** ([2d52dbe](https://github.com/Dicklesworthstone/fastapi_rust/commit/2d52dbe)):
  a middleware that short-circuits in `before()` now also receives its own `after()`,
  and the middleware stack now wraps 404, 405 and automatic `OPTIONS` responses.
- **Request handling** ([1b8d88e](https://github.com/Dicklesworthstone/fastapi_rust/commit/1b8d88e),
  [e9c8dc4](https://github.com/Dicklesworthstone/fastapi_rust/commit/e9c8dc4)): a `Host`
  header with an empty or invalid port (`example.com:`, `example.com:bad`) is rejected
  with 400 instead of dropping the port; the HTTPS redirect answers 400 for a missing
  `Host` (it used to redirect to `localhost`) and for absolute-form targets.
  `TestClient`/`TestServer` now read the whole response stream before returning, so a
  test against an infinite stream (SSE) must not wait on `send()` for headers alone.

### Fixed

- **Router: sibling route candidates are now backtracked instead of silently unroutable.**
  The trie walk committed to the first static or parameter child at each depth and never
  tried a sibling, so `/docs/{venue}/{issuer}/list` beside `/docs/{key}/body` registered
  without a conflict error, appeared in OpenAPI, and 404'd on every request (found in
  production by `midas_edge_api`, 2026-08-28). `match_node` now walks depth-first in
  priority order (static child, then parameter children in registration order) and falls
  back when a subtree dead-ends; an intermediate node reached at the end of the path is
  not a match. Existing matches are unchanged — only paths that previously returned
  `None` can now resolve. Tests: `sibling_params_with_different_names_are_both_reachable`,
  `static_prefix_dead_end_falls_back_to_param_sibling`,
  `intermediate_node_without_routes_is_not_a_match`,
  `backtracking_restores_params_of_abandoned_candidates`.

- **App state and dependency lifetimes** ([e9c8dc4](https://github.com/Dicklesworthstone/fastapi_rust/commit/e9c8dc4)):
  configured application state reaches handlers, and dependency cleanup callbacks now
  run at request completion on every server path (v0.4.4 never ran them in the server).
- **OpenAPI documents** ([1f24fb8](https://github.com/Dicklesworthstone/fastapi_rust/commit/1f24fb8),
  [bd9d3d2](https://github.com/Dicklesworthstone/fastapi_rust/commit/bd9d3d2),
  [b6486c8](https://github.com/Dicklesworthstone/fastapi_rust/commit/b6486c8),
  [69eb3ba](https://github.com/Dicklesworthstone/fastapi_rust/commit/69eb3ba)): the
  served document carries typed request/response/path/query/header schemas, canonical
  path metadata and strict schema checks, and authentication extractors publish their
  security schemes and requirements.
- **HTTPS redirect** ([1b8d88e](https://github.com/Dicklesworthstone/fastapi_rust/commit/1b8d88e)):
  preserves the server-admitted authority and percent-encoded targets.
- **Clock** ([7bb40c6](https://github.com/Dicklesworthstone/fastapi_rust/commit/7bb40c6),
  [46e33c2](https://github.com/Dicklesworthstone/fastapi_rust/commit/46e33c2)):
  `current_time()` is anchored to asupersync's process epoch, fixing an accept loop that
  could stop accepting.
- **Macros** ([e942b6e](https://github.com/Dicklesworthstone/fastapi_rust/commit/e942b6e)):
  optional extractors expand without warnings.

### Known issues

- Dependency cleanup callbacks run inline without a timeout; a cleanup that never
  returns stalls its connection and server drain.
- The idle-shutdown test for `serve_concurrent` is ignored, so shutdown of an idle
  server is not covered by an automated test.

### Dependencies

- Lockfile refresh within existing requirements (14 packages); every direct dependency
  is on its latest major. See `UPGRADE_LOG.md`.

## [v0.4.4] -- 2026-08-24

- `fastapi-core` no longer has any normal dependency on `futures-executor`
  (GH#31). The synchronous `TestClient` API now drives handler futures with a
  crate-local park/unpark executor (`testing::block_on`), and
  `futures-executor` moved to dev-dependencies (still used by `#[cfg(test)]`
  modules). Asupersync-only consumers can depend on `fastapi-core` — default
  features included — without an alternate async runtime entering their
  `Cargo.lock`. No API change; TestClient semantics are identical (the
  previous executor also drove these futures reactor-free).

- `AppBuilder::title` / `version` are now authoritative regardless of call
  order: they also override `AppConfig::name` / `version` from a later
  `.config(...)` call, matching the documented precedence over `OpenApiConfig`
  (test: `builder_metadata_wins_over_later_config_call`).
- README: `HttpError::internal().detail(..)` in the Configuration sketch
  corrected to `.with_detail(..)`; the getting-started example was compiled and
  run from the registry on stable 1.95 and matches its documented output.

---

## [v0.4.3] -- 2026-08-20

**The README's headline example now compiles and runs.** A fresh-eyes pass
that compiled the documented `#[get]` + `&Cx` + `Json<Item>` handler against
the published crate found three independent defects that together meant the
proc-macro route path had never worked for a consumer of `fastapi-rust` — and
nothing in the repo compiled such a handler.

### Fixed

- **Macro expansions could not resolve their own crates.** `#[get]`,
  `#[post]`, `JsonSchema`, `Validate` expand to unanchored `fastapi_core::` /
  `fastapi_router::` / `fastapi_openapi::` paths, so a crate depending only on
  `fastapi-rust` failed with "cannot find crate `fastapi_core`". The facade now
  re-exports those crate names (hidden) at its root and from `prelude`, so
  `use fastapi_rust::prelude::*;` makes the expansions resolve.
- **Handler futures could not borrow the request.** `BoxHandler` returned a
  `'static` future (its doc comment claimed otherwise), so any extractor-based
  or `&Cx` handler failed with "lifetime may not live long enough".
  `BoxHandler` is now `for<'a> Fn(&'a RequestContext, &'a mut Request) ->
  BoxFuture<'a, Response>`; `RouteEntry::new` keeps its `'static`-future
  signature, `RouteEntry::new_boxed` is the general borrowing form, and
  `RouteEntry::from_route` (what the macros emit) uses it.
- **`Json<T>` was extractor-only.** It now implements `IntoResponse`
  (`200`, `application/json`; a serialization failure maps to `500`), so
  `-> Json<T>` and `-> Result<Json<T>, HttpError>` handlers work as documented.

### Added

- `AppBuilder::title` / `version` / `description` (FastAPI's `title=` /
  `version=` / `description=`): set `AppConfig::name`/`version` and, when
  OpenAPI is enabled, the spec's `info`, taking precedence over the same
  fields on an `OpenApiConfig` passed to `.openapi()`. The README had shown
  these for months; they did not exist.
- `From<CancelledError> for HttpError` and `IntoResponse for CancelledError`
  (`499 Client Closed Request`), so `ctx.checkpoint()?` works inside a
  `Result<_, HttpError>` handler. (`Cx::checkpoint` itself returns
  `asupersync::Error`, which deliberately has no blanket `HttpError`
  conversion.)
- `crates/fastapi/tests/macro_routes.rs`: the first compiled end-to-end test
  of the macro route path through `TestClient` — `&Cx` and `&RequestContext`
  handlers, `Path`/`Json` extractors, `Json` and `Result<Json, HttpError>`
  returns, 422 on extractor failure, builder metadata.

### Changed

- README Quick Example and the installer's agent skill now show the exact
  handler shapes that test exercises (`ctx.checkpoint()?` with
  `&RequestContext`; `Result<Json<Item>, HttpError>` for `POST`).

---

## [v0.4.2] -- 2026-08-20

**Real `install.sh` behind the README one-liner.** The "Quick Install"
`curl | bash` line had pointed at a file that never existed in the repo (HTTP
404). It now runs a real installer built to the fleet's installer conventions.

### Added

- `install.sh`: toolchain preflight (rustc >= 1.95, `rustup update` / rustup
  install on request or with `--easy-mode`), crates.io version resolution
  (sparse index -> GitHub releases -> pinned fallback), `--new NAME` scaffold
  that compiles, passes its tests, and serves on stable 1.95, and an AI-agent
  skill (`~/.{claude,codex,gemini,cursor}/skills/fastapi-rust`, release
  tarball first, inline fallback). Gum/ANSI output, proxy support, atomic
  lock, `--offline`, `--quiet`, `--no-gum`, `--force`, `--help`; verified
  under `curl | bash`-style stdin.

### Changed

- README and getting-started dependency snippets now use
  `asupersync = { version = "0.4", default-features = false }` — with default
  features asupersync is nightly-only, so the previous snippet could not build
  on stable even though fastapi-rust 0.4.1 can.

### Representative commits

- [`74bda94`](https://github.com/Dicklesworthstone/fastapi_rust/commit/74bda94) -- install.sh + stable-safe snippets, 0.4.2 bump
- [`99b0160`](https://github.com/Dicklesworthstone/fastapi_rust/commit/99b0160) -- README: Cargo dependency first, installer as an optional subsection (post-tag, docs only)

---

## [v0.4.1] -- 2026-08-20

**Stable-toolchain and metadata correction.** 0.4.0 shipped with two wrong
claims: `rust-version = "1.85"` (the asupersync 0.4 graph needs rustc 1.95 via
`sysinfo`) and a crates.io README whose dependency snippet (`fastapi = { git =
... }`) cannot resolve. Both are fixed here, and the workspace now actually
builds on stable Rust.

### Changed

- **asupersync is consumed with `default-features = false`.** asupersync's
  default feature set includes `nightly-outcome-try` (`#![feature(try_trait_v2)]`),
  which made every default-feature consumer nightly-only. fastapi uses none of
  those features; dropping the defaults lets the whole workspace compile on
  stable 1.95 (`cargo +1.95.0 check --workspace --all-features` verified).
  Features are additive, so consumers that want them can still enable them on
  their own `asupersync` dependency.
- `rust-version` raised from the false `1.85` to the true floor `1.95`
  (README badges, getting-started guide, and the `nightly.yml` MSRV job
  follow). Router `if` nests collapsed into let-chains now that clippy knows
  the MSRV allows them.
- Workspace dependency alias corrected from `fastapi` to `fastapi-rust` (the
  facade's real package name); README/getting-started dependency snippets now
  show the published `fastapi-rust = "0.4.x"` form and `fastapi_rust::` import
  paths.
- CHANGELOG: version timeline added; the 0.3.0/0.3.1 history that was missing
  is recorded below, and the items 0.4.0's notes mis-filed as "since 0.3.1"
  are moved to the 0.3.1 entry where they shipped.

### Representative commits

- [`f1f8b46`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f1f8b46) -- rust-version/docs/CI 1.85 -> 1.95
- [`cf09bb0`](https://github.com/Dicklesworthstone/fastapi_rust/commit/cf09bb0) -- docs and workspace pin aligned with the `fastapi-rust` package name

---

## [v0.4.0] -- 2026-08-20

**Asupersync 0.4 runtime release.** The whole workspace moves from the
asupersync 0.3.x line to `asupersync ^0.4.9`. Because `asupersync::Cx` and
friends are part of fastapi's public API, this is a semver-minor (pre-1.0
breaking) bump: consumers must be on the asupersync 0.4.x line. This is what
lets fastapi-rust share a single runtime with `fsqlite` 0.3.x and
`sqlmodel` 0.4.x in one dependency graph.

### Changed

- **asupersync 0.3.9 -> 0.4.9** (workspace dependency). No source changes were
  required; the 0.4.0 break (capability-threaded tracked session channels) does
  not touch any surface fastapi uses.
- Third-party refresh: `rich_rust` 0.2.3, `regex` 1.13, `insta` 1.48, plus a
  full `Cargo.lock` refresh.
- Lint config: allow the new nightly-2026-08-19 `clippy::assert_is_empty`
  lint workspace-wide (its suggested `assert_eq!(v, [] as [T; 0])` form is less
  readable in tests); the `-D warnings` gate stays green on current nightly.

### Representative commits

- [`badcf8a`](https://github.com/Dicklesworthstone/fastapi_rust/commit/badcf8a) -- asupersync 0.3.9 -> 0.4.9, lints, lockfile, 0.4.0 bump

### Also since 0.3.1 (unreleased until 0.4.0)

- Nightly clippy fallout cleaned so the `-D warnings` gate stays green ([`eda766f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/eda766f)).
- Workspace/crate pin refreshes and `Cargo.lock` regeneration ([`078c279`](https://github.com/Dicklesworthstone/fastapi_rust/commit/078c279), [`27415d6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/27415d6)).

---

## [0.3.1] -- 2026-07-26 (crates.io only; no git tag or GitHub release)

Asupersync 0.3.9 refresh plus the fixes that landed on `main` after v0.3.0
([`e502149`](https://github.com/Dicklesworthstone/fastapi_rust/commit/e502149)).

- **asupersync 0.3.1 -> 0.3.9**, `syn` 2 -> 3, lockfile refresh ([`4372e5b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/4372e5b)).
- Rate-limit middleware bounds key cardinality ([`a8976e8`](https://github.com/Dicklesworthstone/fastapi_rust/commit/a8976e8)).
- Request timeout is enforced by racing the handler at the deadline; timeout made relative ([`fce7428`](https://github.com/Dicklesworthstone/fastapi_rust/commit/fce7428), [`ad2e878`](https://github.com/Dicklesworthstone/fastapi_rust/commit/ad2e878)).
- HTTP/2: correct SETTINGS wire identifiers; tests attach the runtime reactor ([`194acca`](https://github.com/Dicklesworthstone/fastapi_rust/commit/194acca), [`dba3890`](https://github.com/Dicklesworthstone/fastapi_rust/commit/dba3890)).
- Concurrent app serve path; test contexts gated behind the `testing` feature ([`95d7a64`](https://github.com/Dicklesworthstone/fastapi_rust/commit/95d7a64), [`d7b2132`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d7b2132)).
- Cross-platform hardening: OS CSPRNG for salts/CSRF tokens, graceful TCP close, accepted sockets forced to blocking mode on macOS, `flate2` wired into the `compression` feature ([`2cc4675`](https://github.com/Dicklesworthstone/fastapi_rust/commit/2cc4675), [`4d43563`](https://github.com/Dicklesworthstone/fastapi_rust/commit/4d43563), [`85fd035`](https://github.com/Dicklesworthstone/fastapi_rust/commit/85fd035), [`ca6271b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/ca6271b)).
- Security: cargo-audit findings resolved and stale ignores dropped ([`d9438e6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d9438e6), [`b072ef8`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b072ef8)).

---

## [v0.3.0] -- 2026-04-21

- **asupersync 0.2.9 -> 0.3.0** (crates.io) and release of the whole workspace at 0.3.0 ([`785f1be`](https://github.com/Dicklesworthstone/fastapi_rust/commit/785f1be), [`9a948dd`](https://github.com/Dicklesworthstone/fastapi_rust/commit/9a948dd)).
- `.cargo/config.toml` untracked so CI release builds resolve from the registry ([`7adff35`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7adff35)).
- 0.2.1 (2026-03-22, crates.io only) published against asupersync 0.2.9 ([`1755f15`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1755f15)); the server-lifecycle hardening below shipped in it.

---

## Development after v0.2.0 (shipped in 0.2.1 / v0.3.0)

> Commits on `main` since the v0.2.0 tag (`1170506`), as of 2026-03-21.
> HEAD: [`e9bccd3`](https://github.com/Dicklesworthstone/fastapi_rust/commit/e9bccd35309c001c786667fa56fe81ec3a399eca) (13 commits after v0.2.0)

### Server Connection Lifecycle Hardening (2026-03-07)

A focused reliability pass on the TCP server's connection management in `fastapi-http`, fixing multiple race conditions and panic-safety gaps:

- **RAII connection slot cleanup**: introduced `ConnectionSlotGuard` so connection slots are always freed -- even if a handler task panics. The guard is now created *before* spawning the async task, closing a slot-leak window ([`8b29fcb`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8b29fcb89196c8a349f36c28d53c11bfd898a469), [`4a01487`](https://github.com/Dicklesworthstone/fastapi_rust/commit/4a01487a24b9d47f358035badfca0deaa357535b))
- **Panic isolation in connection tasks**: handler futures are wrapped so a panic produces a 500 response and clean drain instead of crashing the accept loop ([`24b7b94`](https://github.com/Dicklesworthstone/fastapi_rust/commit/24b7b94cdb7730d78d53384844cf5a55169d243e))
- **Shutdown-aware accept loop**: `poll_accept` now uses a timeout so the server notices shutdown signals promptly instead of blocking indefinitely ([`cf46b87`](https://github.com/Dicklesworthstone/fastapi_rust/commit/cf46b871d2f0b39a78ee56992e3eaf7972f0dbe4))
- **Race condition elimination**: fixed TOCTOU race in runtime task cleanup test ([`63d9778`](https://github.com/Dicklesworthstone/fastapi_rust/commit/63d9778976d951092cc5a3d8a27e16c6e7092087))
- **Refactored serve_concurrent**: now uses `RuntimeHandle::spawn` and exposes connection helpers for composability ([`04e3206`](https://github.com/Dicklesworthstone/fastapi_rust/commit/04e320647583dc5f143a34ee7d94fc80f1a3f5aa))

### License Update (2026-02-21)

- License changed from MIT to MIT with OpenAI/Anthropic Rider; README references updated ([`ab01e0e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/ab01e0e1369d184e042f6a7099f5b3f45784083f), [`38ada79`](https://github.com/Dicklesworthstone/fastapi_rust/commit/38ada79c3c3071f2ac149c534988264e5a8d58bf))

### Dependency and CI Updates

- Upgrade workspace dependencies and update `Cargo.lock` for asupersync git source and windows-sys ([`4822d57`](https://github.com/Dicklesworthstone/fastapi_rust/commit/4822d57118e220900fae1a72f9111dbca48934ef), [`96fb6ec`](https://github.com/Dicklesworthstone/fastapi_rust/commit/96fb6ec5f77221e900419f1afdacddae5e04e7ec))
- Update `rich_rust` dependency to 0.2.0 in fastapi-output ([`827009a`](https://github.com/Dicklesworthstone/fastapi_rust/commit/827009ae1151cb72f1233ba6411976209c94dfe7))
- Pin asupersync rev for polling 3.11 reactor compatibility ([`9fe499e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/9fe499ee03f39126f042d46af4eb710509c630ec))
- Dependabot: bump GitHub Actions group (multiple PRs on remote branches)

### Housekeeping

- Add missing ephemeral file patterns to `.gitignore` ([`7e8ee5f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7e8ee5f9c1c9289feb66acc49234f5d21b9a0ec4))
- Remove stale `a.out` and `.beads/issues.jsonl.bak` ([`7616b83`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7616b8377dfc93ab694fcd4b6f2b78fb39289c19))
- Add cass (Cross-Agent Session Search) tool reference to AGENTS.md ([`fd488ab`](https://github.com/Dicklesworthstone/fastapi_rust/commit/fd488ab754b1844c22996c8b2adbeae14c29b899))

---

## [v0.2.0] -- 2026-02-15

> **Tag**: [`v0.2.0`](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.2.0)
> **Tag commit**: [`1170506`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1170506a1c467cbed4481e048d075f7771735c8e)
> **GitHub Release**: [fastapi_rust v0.2.0](https://github.com/Dicklesworthstone/fastapi_rust/releases/tag/v0.2.0) (published 2026-02-15)
> **Diff from v0.1.2**: `d12a9de..1170506` (107 commits)

Major hardening and feature release. All 8 workspace crates bumped from 0.1.x to 0.2.0. This release added three large subsystems (WebSocket, HTTP/2, multipart file uploads), removed the Tokio dependency, and completed a comprehensive security audit.

### WebSocket Support (RFC 6455) -- `bd-z09e`

Full RFC 6455 WebSocket protocol, integrated into the App builder and server:

- **Protocol core**: upgrade handshake, binary frame codec, masking, fragmentation, and UTF-8 text validation ([`8b2d273`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8b2d2739f60370b0e7eba4cc5a7bf4d1a1d0b44f), [`870e903`](https://github.com/Dicklesworthstone/fastapi_rust/commit/870e903ca7646c8a0af06bb6af288b0bdce89f34))
- **Routing integration**: WebSocket routes registered alongside HTTP routes in `App` ([`8276ab5`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8276ab519d470d0e89c1c7e07639b7dca29e52a7))
- **Ping/pong handling** with E2E tests ([`8afea7c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8afea7c889199a29311d4cf520fb79c965686b62), [`7e2bf41`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7e2bf41a396a019a998ff4f269594e06c119b3d5))
- **Framing hardened**: close parsing, RSV validation, fragmented text handling ([`9d4cf15`](https://github.com/Dicklesworthstone/fastapi_rust/commit/9d4cf158a6e4a5ec9bab4dbe8bef4decf4b53596), [`846cf63`](https://github.com/Dicklesworthstone/fastapi_rust/commit/846cf632b5f7ad81501f36cc968e512e581a2824))
- **Token-list upgrade**: accept multi-token `Upgrade` headers per spec ([`1cf4a4f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1cf4a4fa1a56f8b480646edbcdd7ce10a2a91281), [`a3007b6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/a3007b6f81f0fbfb1067f0c56b3e1570d499d745))
- **Convenience API**: `send_bytes`, `ping`, `close` methods; close handshake receive fix ([`c7e79e1`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c7e79e1176a930ce6566f57c21c29c9e21430bbd))
- **RFC close codes**: send appropriate 1003/1007 codes before error returns ([`1600402`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1600402b4f7a09912adeb690d9b6ba25f1776f56), [`6f1a895`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6f1a89509166268c9ab8eb2fe71e2b8341fc553f))
- **MessageTooLarge** error variant with frame-length pre-check ([`b8d0832`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b8d0832a627844734db0234f6de25ee79c32c1ce))
- **Subprotocol token validation** in handshake ([`87b1575`](https://github.com/Dicklesworthstone/fastapi_rust/commit/87b1575789dc3a91673becb7eed5942b294f6d31))
- **Handshake rejection tests** and helper extraction ([`f6432ed`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f6432edc437ed3ce3764a1edde0fb4283af8a5e4))

### HTTP/2 Implementation (RFC 7540) -- `bd-2c9t`

Substantial HTTP/2 support built from the ground up:

- **h2c preface + HPACK** decoder with initial E2E test ([`564917f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/564917fe9e41b7489e9ca6900d4fed1a34673e68))
- **Flow control**: full RFC 7540 receive-side flow control with WINDOW_UPDATE emission ([`1993983`](https://github.com/Dicklesworthstone/fastapi_rust/commit/199398373a701c3e08065cdd6e5c1b44f1f476c5)), send-side flow control wired into app/handler paths ([`6b5d281`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6b5d2816a158cfeb0a8ea5b558411659ba3577ef), [`76667a8`](https://github.com/Dicklesworthstone/fastapi_rust/commit/76667a80ae5169ca06e91359bcb253dedb286c7f)), and GOAWAY frame support ([`6b5d281`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6b5d2816a158cfeb0a8ea5b558411659ba3577ef))
- **Window overflow detection** per RFC 7540 section 6.9.1 ([`8b8b731`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8b8b731ea85f195ffcd42bd0feb0fede316d2e87))
- **SETTINGS_INITIAL_WINDOW_SIZE delta overflow** detection ([`1e75de6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1e75de6da3ec2f91439fc1845b5f76c574ec2a00))
- **SETTINGS validation**: ENABLE_PUSH + all RFC 7540 settings recognized ([`a48e9db`](https://github.com/Dicklesworthstone/fastapi_rust/commit/a48e9db9b267ecf8e98078a9359f3bf8c61a4610), [`276b73e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/276b73eaafa900f3c8da9e0eeb5c8cd47e9e0aad))
- **Interleaved frame handling**: WINDOW_UPDATE, PRIORITY, RST_STREAM, and extension frames handled correctly during body reads without dropping connections ([`a8d6dec`](https://github.com/Dicklesworthstone/fastapi_rust/commit/a8d6dec06308d7c43d8cbc0cbc088934dd8ecbd9), [`77753cb`](https://github.com/Dicklesworthstone/fastapi_rust/commit/77753cb0c359400d80ba06450922d64d294a5b49), [`720b16e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/720b16ef264a58589b9d51ce584c6ca91e617ebf), [`b8af645`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b8af6454e2a50d0b999cc8b67c6be8ae0feba52b))
- **GOAWAY/PUSH_PROMISE/DATA-on-stream-0 validation** + PING hardening ([`8c29794`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8c297943bdebdb6c0accc3fbd4b37fec5d3b4d9f))
- **Frame size separation**: split max_frame_size into recv vs peer limits; honor dynamic peer max-frame-size during send waits ([`aa31156`](https://github.com/Dicklesworthstone/fastapi_rust/commit/aa311563c121ea622f1e69e39365b92dee9eafb2), [`b45da8d`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b45da8d2b5926ba283494f268f542b7ad56eb77f))
- **Premature END_STREAM prevention** when flow control clamps send size ([`72b9602`](https://github.com/Dicklesworthstone/fastapi_rust/commit/72b96024bc053a41a4ff8d4a200e4136202e15f4))
- **Stream ID enforcement**, max concurrent streams advertisement, HPACK table cap ([`92e90b8`](https://github.com/Dicklesworthstone/fastapi_rust/commit/92e90b8952e7aa15c4597d3296c3c0a28a8ca99c))
- **CONTINUATION bomb prevention** with header block size limit ([`6a90aa5`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6a90aa5ed44fbc6911b106a1a5afd13ee090c89b))
- **Reject idle DATA/CONTINUATION** frames on unexpected streams ([`330ebb7`](https://github.com/Dicklesworthstone/fastapi_rust/commit/330ebb7f91864866960ee2b074992146157b1bd1))
- E2E test suites for flow control, stream validation, and SETTINGS ([`8aa8ff6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8aa8ff60b0be94b15437f2e0d445d45e1b53da85), [`c1e9d0f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c1e9d0fa08ddb3c68dede5a57c42278038e9ff00), [`d14eb74`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d14eb74b756041f6dcfaf79f3ca332370415d5f9))

### Multipart/Form-Data and File Uploads -- `bd-3ess`

- **Multipart parser** with per-field and total size limits ([`d055e7e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d055e7e87b5c0b7bb02e4dabde06293e171b90b9))
- **Boundary detection hardened** against edge-case payloads ([`771adab`](https://github.com/Dicklesworthstone/fastapi_rust/commit/771adabce2d0d65d2b2567b2b0ba18a264f1dc16))
- **Streaming multipart parser**, `UploadFile` async API (`read`/`write`/`seek`/`close`), and temp-file spooling ([`7af61f0`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7af61f0b10454ae29a30b06c905eb0e9f2fcaec6))
- **Spool-backed file parts** propagated through `MultipartForm` without re-materializing bytes ([`22bfddf`](https://github.com/Dicklesworthstone/fastapi_rust/commit/22bfddfe9a1d7e0aad10845af59c319ca22ba70c))
- **413 extractor mapping** preserved for multipart payloads ([`e4372ca`](https://github.com/Dicklesworthstone/fastapi_rust/commit/e4372cac804c84295d730cef22e5efd84abe99f2))
- **Boundary length cap** to harden parser against abuse ([`afb4b7a`](https://github.com/Dicklesworthstone/fastapi_rust/commit/afb4b7a38da8de6a40868b396bcc2d16da325e37))
- Multipart extractor consolidated into core crate ([`ec35e01`](https://github.com/Dicklesworthstone/fastapi_rust/commit/ec35e013495fce561caef5882c5b8952c9881466))

### HTTP Digest Authentication (RFC 7616 / RFC 2617) -- `bd-gl3v`

- Full Digest auth implementation with RFC 7616 (SHA-256) and RFC 2617 (MD5) support, plus a dedicated extractor ([`3817c16`](https://github.com/Dicklesworthstone/fastapi_rust/commit/3817c16d6fe81a75c1a775e21f3f9f5ba5817821), [`0f2da2c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/0f2da2c7e46fb0b95af3b3be8f0fec71a3f6aca5))

### Security Hardening -- `bd-uz2s`

- **Request smuggling prevention**: reject compound `Transfer-Encoding` headers ([`ee17294`](https://github.com/Dicklesworthstone/fastapi_rust/commit/ee17294c9b97d94de8cb1208089ff453edd43404))
- **Response header injection** protection ([`ad7c2d0`](https://github.com/Dicklesworthstone/fastapi_rust/commit/ad7c2d05154ddc2bac50923925b4d428ccc69dc2))
- **Routing and middleware hardening**: path traversal prevention, CORS origin validation, injection protections ([`17b0976`](https://github.com/Dicklesworthstone/fastapi_rust/commit/17b0976a755d2eeacac2bd9e0d146fff47a8f87e))
- **Content-type validation**, auth token length limits, and UTF-8 URL decoding fixes ([`c95e148`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c95e148519affe54ecaacdda5861e5af102acc4c))
- **URL encoding path segment** fix, root_path normalization, constant_time_eq deduplication ([`cb10d95`](https://github.com/Dicklesworthstone/fastapi_rust/commit/cb10d955f689da3eac596904c44f432c613d170e))
- **Request parsing hardened** with handler path validation ([`db2a892`](https://github.com/Dicklesworthstone/fastapi_rust/commit/db2a892e9926aa85168d3c416cfcade6ca4dd267))
- **Accept-Ranges token** and **Expect token list** parsing tightened ([`7e5d624`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7e5d62499e9c9f0c17a5fcd545f5b3e3dd375d8a), [`a761d5e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/a761d5eaeb9cdf4c6768aeaca064018404162398))
- **Digest auth and multipart Content-Disposition parsing** hardened ([`620ace1`](https://github.com/Dicklesworthstone/fastapi_rust/commit/620ace1f8e764ed750fdc7401a4b06533bd14cad))
- Regression test suites for all parsing hardening work ([`e27818b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/e27818ba31db16c35e8e4ed6e257c851faf950a0))

### Core Framework Improvements

- **Tokio fully removed**: replaced with asupersync-only chunked streaming reads ([`cfe6b87`](https://github.com/Dicklesworthstone/fastapi_rust/commit/cfe6b87290a8647c4a8e576e8216056ac89ec043))
- **Misleading placeholder stubs removed**: async chunked trailers fixed ([`d9afd91`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d9afd91e474c5307c65a1bb060b90e5bb2694dfc))
- **Route macros made runtime-real** (not just compile-time stubs) ([`5f218b4`](https://github.com/Dicklesworthstone/fastapi_rust/commit/5f218b4f22b51c8a2fbebec752b98a928b0469ec))
- **Body size enforcement**: `max_size` limit enforced before completing on `expected_size` ([`886323e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/886323eb79ae722f07883d82678525530639f2b9))
- **Validation parity**: OpenAPI camelCase support, body streaming fixes ([`926b824`](https://github.com/Dicklesworthstone/fastapi_rust/commit/926b824bed6b1e4f838976e26fd78f7384b0c5d4))
- **response_model options**: `by_alias`, `exclude_unset`, `exclude_defaults` fully implemented ([`68376b7`](https://github.com/Dicklesworthstone/fastapi_rust/commit/68376b72492131e25eeffbcb92d321dcc07a64b7))
- **Pre-body validators** wired in; multi-range parsing support added ([`cf1eb95`](https://github.com/Dicklesworthstone/fastapi_rust/commit/cf1eb9507d600560b345db1dbcb3e8e927631bfd))
- **Tuple/unit struct support** in `derive(Validate)` ([`bd23880`](https://github.com/Dicklesworthstone/fastapi_rust/commit/bd238804d36b0d04b0ec5467a211d5fbda810456))
- **Route consolidation**: `Route::new` replaces `Route::with_placeholder_handler` everywhere ([`280bf6b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/280bf6bcffb0ab899fc24d1160d7b9bd2c792494))
- **Parity matrix** added to track feature coverage vs Python FastAPI ([`c827eed`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c827eedf53bb5c52ac87564d580a5e6fb9d09831))
- **Coverage module**: replace hand-built JSON with serde_json for correct escaping ([`9b836e0`](https://github.com/Dicklesworthstone/fastapi_rust/commit/9b836e038ece04a4a250bea8b0de9138b91925f1))

### Release Mechanics

- All 8 workspace crates bumped to 0.2.0 ([`0077351`](https://github.com/Dicklesworthstone/fastapi_rust/commit/0077351f596b22c7e305f87ed9e26ada26786c1c))
- Fix `Debug` derive on `FieldValidation` for syn 2.x compatibility ([`1170506`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1170506a1c467cbed4481e048d075f7771735c8e))
- Merge conflict resolution after workspace publish ([`f9660e2`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f9660e2498c935621d89c52e72b753e6019f031e), [`40365f6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/40365f61b7d90c683f0853917e6e97c67a00a7e6))
- Use local asupersync path to avoid version mismatch with consumers ([`6bae9e8`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6bae9e8cdfd2165a4e56bd6f0b068e4241cb17ff))

---

## [v0.1.2] -- 2026-02-05 (crates.io initial publish)

> No git tag; version set in workspace Cargo.toml.
> **Key commit**: [`d12a9de`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d12a9de34f3d41bc19a0b387eee010af1143258a) -- align workspace deps to 0.1.1 / fastapi-rust 0.1.2
> **Diff from project start**: `1fbd93f..d12a9de` (204 commits over 19 days)

First public crates.io release. The crate was renamed from `fastapi` to `fastapi-rust` (Rust import name `fastapi_rust`) to avoid crate name conflicts. Workspace internal crates versioned at 0.1.1, facade crate at 0.1.2.

### Publish Logistics

- Prepared metadata, docs, and categories for crates.io ([`6b933a4`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6b933a4def3405ae45c01e927f8a7bbb962c88f2))
- Renamed package to `fastapi-rust` for crates.io ([`6631d60`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6631d60dd415fb96def15c822c53c7daa95f5189), [`0c4728c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/0c4728c9903451b43d5864928d9407ff802f6cc8))
- Workspace deps aligned to 0.1.1 (internal crates) and 0.1.2 (facade) ([`d12a9de`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d12a9de34f3d41bc19a0b387eee010af1143258a))

---

## Pre-Release Development (2026-01-17 -- 2026-02-04)

> **Initial commit**: [`1fbd93f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1fbd93f0d25e1a53e1b96c46f9a5d572344e1afd) (2026-01-17)
> Rapid development phase: 204 commits in 19 days, building the framework from spec extraction through a comprehensive feature set ready for crates.io.

### Project Bootstrap (2026-01-17)

The project began with a FastAPI spec extraction exercise, producing an architecture document that maps Python idioms to Rust equivalents (decorators to proc macros, Pydantic to serde + compile-time validation, ASGI to structured concurrency regions).

- FastAPI spec extraction and Rust architecture design ([`1fbd93f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1fbd93f0d25e1a53e1b96c46f9a5d572344e1afd), [`d87e360`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d87e36008099c19911866610461ad336020eaab0))
- asupersync integration architecture ([`40f6eed`](https://github.com/Dicklesworthstone/fastapi_rust/commit/40f6eedfced88628087e2878caa05bd1d728ef3b))
- Workspace initialized with `fastapi-core`, `fastapi-http`, `fastapi-router`, `fastapi-macros`, `fastapi-openapi` crates ([`5cb282f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/5cb282fc38078dff1bd9e7c718daa3807ff60653))

### HTTP Parser and Server

Zero-copy HTTP/1.1 parser and TCP server, built directly on asupersync's I/O primitives with no Tokio/Hyper dependency:

- **Zero-copy HTTP/1.1 parser** with borrowed header types, lifetime-correct `get_all` ([`5cb282f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/5cb282fc38078dff1bd9e7c718daa3807ff60653), [`04ddd37`](https://github.com/Dicklesworthstone/fastapi_rust/commit/04ddd3700ec91cc8e6ac77b3a3190034fc897fb4))
- **TCP server** connection handling with asupersync I/O ([`b098dfe`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b098dfe02fe1d482260722c5cd78bc6eac5ce6e4))
- **Concurrent connection handling** with OpenAPI schema generation ([`605c58c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/605c58c1916d576478231fe031e2ede4ab6dc722))
- **Keep-alive timeout** for idle connections ([`94aaf38`](https://github.com/Dicklesworthstone/fastapi_rust/commit/94aaf3890b01b070a6ea90c038795cb083fcbfc8))
- **Graceful shutdown controller** with coordinated server shutdown ([`021b058`](https://github.com/Dicklesworthstone/fastapi_rust/commit/021b0589e7254f313f1837c56e563e5b4b08ebc1))
- **HEAD request handling** per RFC 7231 ([`3af3b1a`](https://github.com/Dicklesworthstone/fastapi_rust/commit/3af3b1ab75e03089fc8ca0864d65417ee015a753))
- **Async streaming body readers** and security schemes ([`f1905a9`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f1905a9d859dc313404ca660169f36d3e646bc1a))
- **Link header builder** and HTTP pipelining tests ([`3237924`](https://github.com/Dicklesworthstone/fastapi_rust/commit/32379246c645b71e4eb6029aaea00ad6d8f401dc))
- **API versioning** and HTTP trailers support ([`fbd2e63`](https://github.com/Dicklesworthstone/fastapi_rust/commit/fbd2e6385afe5da00fa0a7effdbb972442677270))
- **ETag conditionals** and trailing slash redirect ([`6158538`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6158538290fe7e09e39e930cf4be5d7eea69e14d))
- **Static file serving** with caching support ([`48db8f3`](https://github.com/Dicklesworthstone/fastapi_rust/commit/48db8f3f6b929a3f54d1eba48cb808f6f7e8231a))
- **Server metrics** and response examples ([`12297e5`](https://github.com/Dicklesworthstone/fastapi_rust/commit/12297e59dfa8a349c4058e435a88520aa2f1d5c5))
- Replaced polling-based timeout with asupersync async timeout ([`f4fe3f0`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f4fe3f02e9d10af14ea3024b97a4b3486d4a88d8))

### Routing

Radix trie router with compile-time route validation via proc macros:

- **Radix trie router** with path matching and conflict detection ([`7c35166`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7c351667e4bc0e46920ab0dd22e65864fae57bfa))
- **Route priority scoring** and enhanced match semantics ([`9e0e06b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/9e0e06b84eba51e92473f89e54eecae1e37d5c55))
- **Route registry** and centralized route management ([`169d8e1`](https://github.com/Dicklesworthstone/fastapi_rust/commit/169d8e18940ca5f0c60169971c350463266c7e38))
- **Route constraint validation** and trie enhancements ([`bccc5d5`](https://github.com/Dicklesworthstone/fastapi_rust/commit/bccc5d5e34a0488a0054ddf0d5684c94f300c991))
- **Zero-allocation path matching** with stack buffer ([`4812562`](https://github.com/Dicklesworthstone/fastapi_rust/commit/481256255031c22baac9eb2e3952ab757714c098))
- **308 Permanent Redirect** for route lookups ([`3dd5d5c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/3dd5d5cff1c2b123cd687e8566a03fef0e92be7e))
- **Sub-application mounting** support ([`f0ed512`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f0ed51225f89eee8cf6c91a220a9d20bd71fe54a))
- **URL generation** / reverse routing system ([`3199dce`](https://github.com/Dicklesworthstone/fastapi_rust/commit/3199dcec10d471e770fae5121442bfe325ac94bc))
- **Route-level security requirements** ([`adfd86f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/adfd86f947115d8ce7e38dcc40adde978ccee0fb))
- **Trie optimization** and route macro improvements ([`3dccce0`](https://github.com/Dicklesworthstone/fastapi_rust/commit/3dccce0c1c7611f30c13ca89e34f537d2a8941cc), [`df1d547`](https://github.com/Dicklesworthstone/fastapi_rust/commit/df1d54758223030871178b3e13a0e9412a587b1a))

### Extractors

Type-driven extractors that declare parameter sources and let the framework handle extraction and validation:

- **Path\<T\>** extractor for typed path parameter extraction ([`8605732`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8605732821f61c520680b8c9df7f4ad50d91d8de))
- **BearerToken** extractor for auth header parsing ([`fe4ab99`](https://github.com/Dicklesworthstone/fastapi_rust/commit/fe4ab99430d292e8d72f8960cb72bd5d61bf90b1))
- **Form body** extractor for URL-encoded data ([`285f012`](https://github.com/Dicklesworthstone/fastapi_rust/commit/285f012972d9708fa46ef7a512a0b704949acadb))
- **API key extractors**: `ApiKeyHeader`, `ApiKeyQuery`, `ApiKeyCookie` ([`99d8967`](https://github.com/Dicklesworthstone/fastapi_rust/commit/99d89672ec2a4afdffd2d1c99a5de5a10eb4db71), [`2d33a70`](https://github.com/Dicklesworthstone/fastapi_rust/commit/2d33a7076908fa3682a76ac2917cd3a07cbf64c1))
- **Raw body extractors**: `Bytes`, `StringBody` ([`92cec70`](https://github.com/Dicklesworthstone/fastapi_rust/commit/92cec70b7774888bcce3c764bf47bd439abbaa7d))
- **Range request** support ([`50aacd6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/50aacd6c719ae4b89e2244913396ffa04d8b228f))
- **Content negotiation** system ([`fe107b1`](https://github.com/Dicklesworthstone/fastapi_rust/commit/fe107b185915f123240904242db301023a2cd030))
- **DigestAuth** extractor and fault injection module ([`2d1706c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/2d1706cc1504a740f2bab1416174b5d5541c14bc))
- **Pagination helpers** and response wrapper ([`24c2cc6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/24c2cc6dcb505f7191a1dd91711e4a35750edc5d))

### Middleware

Composable middleware with onion model execution (first registered runs first on the way in, last on the way out):

- **Middleware system** with before/after hooks ([`349e201`](https://github.com/Dicklesworthstone/fastapi_rust/commit/349e20185fde046cc81bbe366f971f00f7dca5a1))
- **CORS middleware** with configurable origins, methods, headers ([`867e8ae`](https://github.com/Dicklesworthstone/fastapi_rust/commit/867e8ae4df68362e365161efc97d3cfde72583ea))
- **CSRF middleware** with token validation ([`867e8ae`](https://github.com/Dicklesworthstone/fastapi_rust/commit/867e8ae4df68362e365161efc97d3cfde72583ea))
- **Cache-Control middleware** with builder API ([`40e618f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/40e618fdb921d1fb38329fd68d0ac27c3d10698c))
- **Response interceptors and transformers** ([`175e543`](https://github.com/Dicklesworthstone/fastapi_rust/commit/175e54337a3f392a28b4506a426cc56629a2c177))
- **Response timing metrics** collection ([`978c981`](https://github.com/Dicklesworthstone/fastapi_rust/commit/978c9812e8dcaf23384a388c14c4893d0567daeb))
- **RequestId middleware** and request/response logger ([`349e201`](https://github.com/Dicklesworthstone/fastapi_rust/commit/349e20185fde046cc81bbe366f971f00f7dca5a1))

### Dependency Injection

- **Request-scoped DI** with caching: resolve once per request or per call ([`6e711b4`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6e711b4f315752399da1146d7b88a5a03e8b6645), [`7892d0a`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7892d0aa12545fa7fdd3e42a4812dbf33d4dd4ee))
- **Dependency override** integration for testing ([`64d94f3`](https://github.com/Dicklesworthstone/fastapi_rust/commit/64d94f3ee724d7099c014aa7883b2cd0cb064460), [`d47744b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d47744b655b859baee0f02f4eb52743a58a59ffc))
- **Scope constraint validation** (request, function, no-cache) ([`7a53822`](https://github.com/Dicklesworthstone/fastapi_rust/commit/7a538221394ce2c92a35e14e494e920dc6a951d9))
- **Circular dependency detection** with tests ([`63f5aa6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/63f5aa61f12772436cf0a7b5c0892484a0716545))

### OpenAPI Specification Generation

- **OpenAPI 3.1 schema generation** from route metadata ([`605c58c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/605c58c1916d576478231fe031e2ede4ab6dc722))
- **Validation constraints** embedded in schema ([`09ba510`](https://github.com/Dicklesworthstone/fastapi_rust/commit/09ba5101a710aaf06ed413b69b9b37a9dc65fed9))
- **Security schemes** support ([`f1905a9`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f1905a9d859dc313404ca660169f36d3e646bc1a))
- **Swagger UI and ReDoc** documentation endpoints ([`8bd462f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8bd462f2e9a96274883119409ff1b892d62147a1))
- **Compile-time response type verification** for OpenAPI consistency ([`a173b98`](https://github.com/Dicklesworthstone/fastapi_rust/commit/a173b98f6c75a4b6960d11a15bfa307e14d88418))
- **Compile-time JSON validation** for schema examples ([`bece7c2`](https://github.com/Dicklesworthstone/fastapi_rust/commit/bece7c2fd635f19fed2c5c68d71c1a12dc18d938))
- **Auth indicators** and **schema depth limiting** in OpenAPI display ([`0e746be`](https://github.com/Dicklesworthstone/fastapi_rust/commit/0e746be9d8098d89417b766f2e3de66fc0c468cf), [`c75bf1d`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c75bf1d7796cc792d536bb906414b9246ae8bc7f))
- **Response examples** in generated spec ([`12297e5`](https://github.com/Dicklesworthstone/fastapi_rust/commit/12297e59dfa8a349c4058e435a88520aa2f1d5c5))

### Procedural Macros

- **Route macros**: `#[get]`, `#[post]`, etc. generating real route registrations ([`5cb282f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/5cb282fc38078dff1bd9e7c718daa3807ff60653))
- **`#[derive(Validate)]`** with email, phone, contains, starts_with, ends_with validators ([`b1b9c3f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b1b9c3f504a99f2f1839021328e12191bc1e449e), [`baa47d1`](https://github.com/Dicklesworthstone/fastapi_rust/commit/baa47d190b12f21ca45c4a972a2e18e7fcb16482), [`1a18c2a`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1a18c2ac24a71c3109663bcacc4a3db37d8057f6))
- **`#[derive(JsonSchema)]`** with generic type support and improved error spans ([`3666ddf`](https://github.com/Dicklesworthstone/fastapi_rust/commit/3666ddfebf02ed5becb3d36d2ff589e5fccdd5fe))
- **Parameter macro** and OpenAPI spec enhancements ([`a777064`](https://github.com/Dicklesworthstone/fastapi_rust/commit/a77706445f58b8475a3d823fe52351cc9f8c2be6))

### Testing Infrastructure

- **TestClient** for in-process HTTP testing without network I/O ([`643605e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/643605e96cfdfbeee63b160fe6a1a14681229cd7))
- **Deterministic testing** with seed-based execution ordering via asupersync Lab runtime
- **Test fixture framework** for reducing boilerplate ([`0d2ae4e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/0d2ae4e326360f92603aab5cd05d41499a8d6ef7))
- **Property-based testing helpers** ([`ca3fc33`](https://github.com/Dicklesworthstone/fastapi_rust/commit/ca3fc33fa70ce8c0b267fd7e05ffa53f5c073c14))
- **Test coverage tracking and reporting** ([`2e31169`](https://github.com/Dicklesworthstone/fastapi_rust/commit/2e31169ba24b463dd1a6e12c649262b09b055dfa))
- **Visual regression tests** with insta snapshots ([`b404000`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b40400086415b96d07240cf01a4e4de4745bf956))
- **HTTP security test suite** ([`bd9fab9`](https://github.com/Dicklesworthstone/fastapi_rust/commit/bd9fab9f498c51f88458c273723e06d9d766c6f9))
- **HTTP benchmarks** for parser performance ([`19cfc8e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/19cfc8e3e591b93ad48f9cb6ccacdad8e5774903))

### Security and Cryptography

- **Password hashing** and load testing modules ([`b43516d`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b43516df8e1e962d8abb8c4e745adc6ae7b368dc))
- **Timing-safe comparison** utilities ([`fe6a4a1`](https://github.com/Dicklesworthstone/fastapi_rust/commit/fe6a4a123095b2c7597d8a80119bb963865526f0))
- **CSRF token generation** fixed to use CSPRNG, weak fallback removed ([`6c6a55b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6c6a55b0938aa6813aaecd3afadf24dd7304479e), [`0237e83`](https://github.com/Dicklesworthstone/fastapi_rust/commit/0237e83600a069d85d96a9b1f033e37fe66b69de))
- **PBKDF2 iterations increased**, HTML escaping added, chunk sizes limited ([`346c885`](https://github.com/Dicklesworthstone/fastapi_rust/commit/346c8858ab70f7a8c613431b1fc670c2be23e233))
- **Password validation**: reject invalid base64 instead of silently skipping ([`b8b6be8`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b8b6be81bfd211bbff8f2f3059c423d3af5f2a91))
- **Hidden path traversal** fix in static files, percent-decode, header casing ([`c7f0e54`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c7f0e54b7d5c6f4bf537c5fb07521575deb6f5c6))
- **Multipart/query parsing hardened**, fail-fast on missing CSPRNG ([`8603bc0`](https://github.com/Dicklesworthstone/fastapi_rust/commit/8603bc0c67cd9f2b80204df9c57deaaa55f9853a))
- **Digest-auth substring match** prevention ([`20e08cb`](https://github.com/Dicklesworthstone/fastapi_rust/commit/20e08cbb5eb0674b8210169de707e5e2748d8f2a))
- **Integer overflow prevention** in `ByteRange::len` ([`35b0ed9`](https://github.com/Dicklesworthstone/fastapi_rust/commit/35b0ed9f0992354d1bfa21fbd8e094130395e6ae))
- **XSS fix** in coverage reports ([`6c6a55b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/6c6a55b0938aa6813aaecd3afadf24dd7304479e))
- Critical vulnerabilities and hot-path optimizations ([`94467b6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/94467b6757aac60ab301975a79e95602a7ea5104), [`64deafa`](https://github.com/Dicklesworthstone/fastapi_rust/commit/64deafa49a130051cb0668a1e22f10bd463beedd))
- Email and URL validation improved in macros ([`bf60b21`](https://github.com/Dicklesworthstone/fastapi_rust/commit/bf60b211915041a73ece68ffafe24c1aec4e57bf))
- Salt generation switched to `/dev/urandom` ([`c98fec5`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c98fec559679d05443962facc98a86d67c613b19))

### Performance Optimizations

- **Zero-allocation header lookup** for lowercase names ([`108edc2`](https://github.com/Dicklesworthstone/fastapi_rust/commit/108edc21fe224f1bbdfb9cac5958a629b7b1bb81))
- **Regex pattern caching** with `OnceLock` and compile-time validation ([`580ac53`](https://github.com/Dicklesworthstone/fastapi_rust/commit/580ac531b800ed1f384e3221a5966ff459dd1149))
- **Zero-allocation Connection header parsing** for common tokens ([`9b8a5bf`](https://github.com/Dicklesworthstone/fastapi_rust/commit/9b8a5bfbb87bf0d5a64c4f17f911c423ba63d913))
- **Zero-copy header insertion** via `insert_from_slice` ([`f6089ec`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f6089ec22788938a96738337808017a26245e283), [`907acff`](https://github.com/Dicklesworthstone/fastapi_rust/commit/907acff4f92e6d5568afa422397c1f190b04de1b))
- **Pre-lowercase host patterns** at config time ([`2bd2437`](https://github.com/Dicklesworthstone/fastapi_rust/commit/2bd24375f0311d7504e9b79a7dec5e8b05d02ce3))
- **Zero-allocation path matching** with stack buffer in router ([`4812562`](https://github.com/Dicklesworthstone/fastapi_rust/commit/481256255031c22baac9eb2e3952ab757714c098))
- Migrate from `std::sync::Mutex` to `parking_lot` across dependency, coverage, testing, rate limiter, and output modules ([`4ed3169`](https://github.com/Dicklesworthstone/fastapi_rust/commit/4ed316983e7d45e2c34b60a16ddb5064f93af370), [`c84c3c6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/c84c3c6dbc7d75bbeda3a24935ec641e1c4bbaf9), [`fdb865f`](https://github.com/Dicklesworthstone/fastapi_rust/commit/fdb865f869b99b53d9e42135636415a0022acc1c), [`697a09c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/697a09cf7bace6e1c1cff8f91aabc8c80034af66))
- Improved panic handling and reduced allocations in HTTP handling ([`01df1fa`](https://github.com/Dicklesworthstone/fastapi_rust/commit/01df1facbe71de1c13a80262b437f3053967232d))

### Structured Logging and Observability

- **Structured logging** with span-based tracing infrastructure ([`666047b`](https://github.com/Dicklesworthstone/fastapi_rust/commit/666047b1090df1ca191d8fd390b809edceb30571))
- **Output facade** with AI agent mode detection ([`af8457c`](https://github.com/Dicklesworthstone/fastapi_rust/commit/af8457ce9d7dd3114f4b63d38ea1a1b909509669))
- **fastapi-output crate** with theme system, icons, spacing, accessibility, and rich display components ([`63f5aa6`](https://github.com/Dicklesworthstone/fastapi_rust/commit/63f5aa61f12772436cf0a7b5c0892484a0716545), [`1d4b619`](https://github.com/Dicklesworthstone/fastapi_rust/commit/1d4b6195807b05a539c0e94808b985e86e810cd0), [`744deae`](https://github.com/Dicklesworthstone/fastapi_rust/commit/744deae592527b77c8633fb654221919161e71d5))
- **BackgroundTasks** improvements and timing tests ([`dff52c2`](https://github.com/Dicklesworthstone/fastapi_rust/commit/dff52c2ed7920580b1b97d062d47c952b794f003))

### Documentation and CI

- Comprehensive `ARCHITECTURE.md` ([`611beb5`](https://github.com/Dicklesworthstone/fastapi_rust/commit/611beb5b5d0b687b267b449bc4a95185fa9f35ec))
- README with hero illustration, CI badges, and quick example ([`361d1dc`](https://github.com/Dicklesworthstone/fastapi_rust/commit/361d1dca654258963e14087c84cd0ab0ebb0edcc), [`16d0050`](https://github.com/Dicklesworthstone/fastapi_rust/commit/16d0050c8525f826dde270fa8ec8826044046525))
- Cookbook, migration guide, and demo application in rustdoc ([`dbcd0a8`](https://github.com/Dicklesworthstone/fastapi_rust/commit/dbcd0a8eccc3ef0e01767cc7ee94a46dd7819b72))
- Comprehensive rustdoc for all major config structs ([`f3b8e68`](https://github.com/Dicklesworthstone/fastapi_rust/commit/f3b8e6892073ad470e22f9876d5f521a58c890d3))
- Feature flags and crate structure tables ([`b784313`](https://github.com/Dicklesworthstone/fastapi_rust/commit/b78431361f873afce32e9dd8e4946513c72283c2))
- All rustdoc broken link and HTML warnings resolved ([`0981b46`](https://github.com/Dicklesworthstone/fastapi_rust/commit/0981b46bcc549da6a7408c1203a243fd3c0f3e1d))
- GitHub Actions CI: build, test, clippy, rustfmt, docs ([`16d0050`](https://github.com/Dicklesworthstone/fastapi_rust/commit/16d0050c8525f826dde270fa8ec8826044046525), [`546b07e`](https://github.com/Dicklesworthstone/fastapi_rust/commit/546b07e3ace5843644bab5beebc74e07440370c1))
- MIT License added ([`2ae94b1`](https://github.com/Dicklesworthstone/fastapi_rust/commit/2ae94b1851dd8dcc9c0a2dec9eb093e48c1f879e))
- Auth example with bearer token authentication ([`d9b33d4`](https://github.com/Dicklesworthstone/fastapi_rust/commit/d9b33d44cbb7b875870b9dc3677674341ba9e613))

---

## Summary Statistics

| Metric | Value |
|--------|-------|
| First commit | 2026-01-17 |
| Total commits (main) | 325 |
| Tagged releases | 1 (`v0.2.0`) |
| GitHub releases | 1 (`v0.2.0`, 2026-02-15) |
| crates.io publishes | 1 (`v0.1.2`, 2026-02-05) |
| Workspace crates | 8 |
| Current version | 0.2.0 |
| Remote branches | 5 (main, master, 3 dependabot) |

---

*This changelog was reconstructed from git history on 2026-03-21.*
