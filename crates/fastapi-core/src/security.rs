//! Scoped authentication dependencies and OAuth2 requirements.
//!
//! Security scopes describe what the application requires. Providers remain
//! responsible for validating credentials and enforcing the granted scopes.

use crate::app::StateContainer;
use crate::context::RequestContext;
use crate::dependency::{DefaultDependencyConfig, Depends, DependsConfig, FromDependency};
use crate::extract::FromRequest;
use crate::request::Request;
use fastapi_openapi::{SecurityMetadata, SecurityScheme};
use std::convert::Infallible;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};

/// Required OAuth2 scopes accumulated along the current dependency branch.
///
/// This extractor supplies requirements, never permissions granted by a token.
/// An authentication provider must validate the token and check that its granted
/// scopes satisfy every entry here. Nested [`Security`] dependencies add their scopes
/// in first-occurrence order, with duplicates removed. Siblings remain isolated.
///
/// Extract this directly with [`FromRequest`], or borrow
/// [`RequestContext::security_scopes`] inside a provider.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecurityScopes {
    /// Combined requirements, preserving their first occurrence.
    pub scopes: Vec<String>,
    /// Combined requirements separated by spaces, suitable for an OAuth2 challenge.
    pub scope_str: String,
}

impl SecurityScopes {
    pub(crate) fn with_additional(&self, additional: &[&str]) -> Self {
        validate_scope_tokens(additional.iter().copied());
        let mut scopes = self.scopes.clone();
        for scope in additional {
            if !scopes.iter().any(|existing| existing.as_str() == *scope) {
                scopes.push((*scope).to_owned());
            }
        }
        Self {
            scope_str: scopes.join(" "),
            scopes,
        }
    }
}

impl FromRequest for SecurityScopes {
    type Error = Infallible;

    async fn from_request(ctx: &RequestContext, _req: &mut Request) -> Result<Self, Self::Error> {
        Ok(ctx.security_scopes().clone())
    }
}

/// Static OAuth2 scopes required by a [`Security`] dependency.
///
/// Scope tokens follow [RFC 6749 section 3.3](https://www.rfc-editor.org/rfc/rfc6749#section-3.3):
/// nonempty printable ASCII excluding
/// space, double quote and backslash. Invalid declarations are configuration
/// errors and panic during extraction or OpenAPI generation. An empty slice is
/// allowed and means authentication without additional scope requirements.
pub trait SecurityScopeConfig {
    /// Scopes added to any requirements inherited from the parent dependency.
    const SCOPES: &'static [&'static str];
}

/// An authentication dependency with explicit OAuth2 scope requirements.
///
/// `T` implements [`FromDependency`] and performs the application's credential and
/// permission checks. `S` implements [`SecurityScopeConfig`]. `C` selects the same
/// caching and resource lifetime policies as [`Depends`], including [`crate::NoCache`]
/// and [`crate::FunctionScope`]. Required scopes participate in the cache key for the entire
/// nested dependency graph, including overrides and cleanup dependencies.
///
/// OpenAPI uses `T`'s explicit authentication metadata. Forward metadata from the
/// credential extractor or nested [`Security`] dependency in the provider's
/// [`FromDependency::security_metadata_with_state`] hook; Rust provider bodies are not inferred.
/// Required scopes are added to OAuth2 scheme metadata. Basic and API-key
/// metadata retain their existing requirements, while runtime scope propagation
/// still works for application-specific authorization.
///
/// `Option<Security<T, S>>` accepts absence only when [`FromDependency::is_missing`] classifies its
/// original typed rejection as missing. Invalid credentials and insufficient
/// permissions are never automatically converted into anonymous access.
#[derive(Debug, Clone)]
pub struct Security<T, S, C = DefaultDependencyConfig>(pub T, PhantomData<(S, C)>);

impl<T, S, C> Security<T, S, C> {
    /// Wrap an already resolved dependency.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self(value, PhantomData)
    }

    /// Return the resolved dependency.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T, S, C> Deref for Security<T, S, C> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T, S, C> DerefMut for Security<T, S, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T, S, C> FromRequest for Security<T, S, C>
where
    T: FromDependency,
    S: SecurityScopeConfig,
    C: DependsConfig,
{
    type Error = T::Error;

    fn is_missing(error: &Self::Error) -> bool {
        T::is_missing(error)
    }

    fn security_metadata() -> Option<SecurityMetadata> {
        with_required_scopes::<S>(T::security_metadata())
    }

    fn security_metadata_with_state(state: &StateContainer) -> Option<SecurityMetadata> {
        with_required_scopes::<S>(T::security_metadata_with_state(state))
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        // The branch owns its immutable scope set. Dropping a pending or failed
        // extraction cannot leak requirements into a parent or sibling.
        let scoped = ctx.with_security_scopes(S::SCOPES);
        Depends::<T, C>::from_request(&scoped, req)
            .await
            .map(|dependency| Self::new(dependency.into_inner()))
    }
}

fn validate_scope_tokens<'a>(scopes: impl IntoIterator<Item = &'a str>) {
    for scope in scopes {
        assert!(
            !scope.is_empty()
                && scope
                    .bytes()
                    .all(|byte| matches!(byte, 0x21 | 0x23..=0x5b | 0x5d..=0x7e)),
            "invalid OAuth2 scope token {scope:?}: expected nonempty printable ASCII excluding space, double quote and backslash"
        );
    }
}

fn with_required_scopes<S: SecurityScopeConfig>(
    metadata: Option<SecurityMetadata>,
) -> Option<SecurityMetadata> {
    validate_scope_tokens(S::SCOPES.iter().copied());
    metadata.map(|mut metadata| {
        if matches!(&metadata.scheme, SecurityScheme::OAuth2 { .. }) {
            validate_scope_tokens(metadata.scopes.iter().map(String::as_str));
            let mut required: Vec<String> = Vec::new();
            for scope in S::SCOPES
                .iter()
                .copied()
                .chain(metadata.scopes.iter().map(String::as_str))
            {
                if !required.iter().any(|existing| existing.as_str() == scope) {
                    required.push(scope.to_owned());
                }
            }
            metadata.scopes = required;
        }
        metadata
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependency::{
        CleanupFn, DependencyOverrides, DependencyScope, DependsCleanup,
        FromDependencyWithCleanup, FunctionScope, NoCache,
    };
    use crate::request::Method;
    use asupersync::Cx;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    struct Read;
    impl SecurityScopeConfig for Read {
        const SCOPES: &'static [&'static str] = &["orders:read"];
    }

    struct Admin;
    impl SecurityScopeConfig for Admin {
        const SCOPES: &'static [&'static str] = &["orders:admin"];
    }

    struct ReadAndProfile;
    impl SecurityScopeConfig for ReadAndProfile {
        const SCOPES: &'static [&'static str] = &["orders:read", "profile"];
    }

    struct Reordered;
    impl SecurityScopeConfig for Reordered {
        const SCOPES: &'static [&'static str] = &["profile", "orders:read", "profile"];
    }

    struct ProfileAndAdmin;
    impl SecurityScopeConfig for ProfileAndAdmin {
        const SCOPES: &'static [&'static str] = &["profile", "orders:admin"];
    }

    #[derive(Clone, Default)]
    struct Trace {
        calls: Arc<AtomicUsize>,
        events: Arc<Mutex<Vec<String>>>,
    }

    fn context() -> (RequestContext, Trace) {
        let ctx = RequestContext::new(Cx::for_testing(), 1);
        let trace = Trace::default();
        ctx.dependency_cache().insert(trace.clone());
        (ctx, trace)
    }

    fn trace_state(ctx: &RequestContext) -> Trace {
        ctx.dependency_cache().get::<Trace>().unwrap()
    }

    fn request() -> Request {
        Request::new(Method::Get, "/")
    }

    #[derive(Clone)]
    struct Captured {
        serial: usize,
        required: SecurityScopes,
    }

    impl FromDependency for Captured {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            Ok(Self {
                serial: trace_state(ctx).calls.fetch_add(1, Ordering::SeqCst) + 1,
                required: SecurityScopes::from_request(ctx, req).await?,
            })
        }
    }

    #[derive(Clone)]
    struct Nested {
        before: SecurityScopes,
        child: SecurityScopes,
        after: SecurityScopes,
    }

    impl FromDependency for Nested {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let before = SecurityScopes::from_request(ctx, req).await?;
            let child = Security::<Captured, ProfileAndAdmin>::from_request(ctx, req).await?;
            let after = SecurityScopes::from_request(ctx, req).await?;
            Ok(Self {
                before,
                child: child.into_inner().required,
                after,
            })
        }
    }

    #[test]
    fn nested_requirements_accumulate_without_leaking_to_parent_or_sibling() {
        let (ctx, _) = context();
        let mut req = request();
        let nested = futures_executor::block_on(
            Security::<Nested, ReadAndProfile>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(nested.before.scopes, ["orders:read", "profile"]);
        assert_eq!(
            nested.child.scopes,
            ["orders:read", "profile", "orders:admin"]
        );
        assert_eq!(nested.child.scope_str, "orders:read profile orders:admin");
        assert_eq!(nested.after, nested.before);
        assert!(ctx.security_scopes().scopes.is_empty());

        let sibling = futures_executor::block_on(
            Security::<Captured, Admin>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(sibling.required.scopes, ["orders:admin"]);
        let unscoped = futures_executor::block_on(Depends::<Captured>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        assert!(unscoped.required.scopes.is_empty());
    }

    #[test]
    fn scope_sets_partition_cache_and_ignore_order_and_duplicates() {
        let (ctx, trace) = context();
        let mut req = request();
        let first = futures_executor::block_on(
            Security::<Captured, ReadAndProfile>::from_request(&ctx, &mut req),
        )
        .unwrap();
        let reordered = futures_executor::block_on(
            Security::<Captured, Reordered>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(first.serial, reordered.serial);

        let different = futures_executor::block_on(
            Security::<Captured, Admin>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_ne!(first.serial, different.serial);
        let unscoped = futures_executor::block_on(Depends::<Captured>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        assert_ne!(first.serial, unscoped.serial);
        assert_ne!(different.serial, unscoped.serial);
        assert_eq!(trace.calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn security_preserves_no_cache_and_function_lifetime_configuration() {
        let (ctx, trace) = context();
        let mut req = request();
        let first = futures_executor::block_on(
            Security::<Captured, Read, NoCache>::from_request(&ctx, &mut req),
        )
        .unwrap();
        let second = futures_executor::block_on(
            Security::<Captured, Read, NoCache>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_ne!(first.serial, second.serial);

        let cached = futures_executor::block_on(
            Security::<Captured, Read, FunctionScope>::from_request(&ctx, &mut req),
        )
        .unwrap();
        let reused = futures_executor::block_on(
            Security::<Captured, Read, FunctionScope>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(cached.serial, reused.serial);
        futures_executor::block_on(ctx.run_function_cleanups());
        let reacquired = futures_executor::block_on(
            Security::<Captured, Read, FunctionScope>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_ne!(cached.serial, reacquired.serial);
        assert_eq!(trace.calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn overrides_observe_and_cache_each_scope_set_and_replacements() {
        let overrides = Arc::new(DependencyOverrides::new());
        let ctx = RequestContext::with_overrides(Cx::for_testing(), 1, Arc::clone(&overrides));
        let trace = Trace::default();
        ctx.dependency_cache().insert(trace.clone());
        let mut req = request();
        let original = futures_executor::block_on(
            Security::<Captured, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();

        overrides.insert::<Captured, _, _>(|ctx, _req| {
            let required = ctx.security_scopes().clone();
            let serial = trace_state(ctx).calls.fetch_add(1, Ordering::SeqCst) + 100;
            async move { Ok(Captured { serial, required }) }
        });
        let read = futures_executor::block_on(
            Security::<Captured, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();
        let admin = futures_executor::block_on(
            Security::<Captured, Admin>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(read.required.scopes, ["orders:read"]);
        assert_eq!(admin.required.scopes, ["orders:admin"]);
        assert_ne!(read.serial, admin.serial);
        let reused = futures_executor::block_on(
            Security::<Captured, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(read.serial, reused.serial);

        overrides.insert::<Captured, _, _>(|ctx, _req| {
            let required = ctx.security_scopes().clone();
            async move { Ok(Captured { serial: 999, required }) }
        });
        let replaced = futures_executor::block_on(
            Security::<Captured, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(replaced.serial, 999);
        overrides.clear();
        let restored = futures_executor::block_on(
            Security::<Captured, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(restored.serial, original.serial);
    }

    #[derive(Clone)]
    struct Managed {
        serial: usize,
    }

    impl FromDependencyWithCleanup for Managed {
        type Value = Self;
        type Error = Infallible;

        async fn setup(
            ctx: &RequestContext,
            _req: &mut Request,
        ) -> Result<(Self, Option<CleanupFn>), Self::Error> {
            let trace = trace_state(ctx);
            let serial = trace.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let scopes = ctx.security_scopes().scope_str.clone();
            trace.events.lock().push(format!("setup {scopes}"));
            let cleanup: CleanupFn = Box::new(move || {
                Box::pin(async move {
                    trace.events.lock().push(format!("cleanup {scopes}"));
                })
            });
            Ok((Self { serial }, Some(cleanup)))
        }
    }

    #[derive(Clone)]
    struct UsesFunction(Managed);

    impl FromDependency for UsesFunction {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let resource =
                DependsCleanup::<Managed, FunctionScope>::from_request(ctx, req).await?;
            Ok(Self(resource.into_inner()))
        }
    }

    struct RequestLifetime;
    impl DependsConfig for RequestLifetime {
        const USE_CACHE: bool = true;
        const SCOPE: Option<DependencyScope> = Some(DependencyScope::Request);
    }

    #[test]
    fn all_scope_partitions_retain_function_provenance_and_lifo_cleanup() {
        let (ctx, trace) = context();
        let mut req = request();
        let read = futures_executor::block_on(
            Security::<UsesFunction, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();
        let admin = futures_executor::block_on(
            Security::<UsesFunction, Admin>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_ne!(read.0.0.serial, admin.0.0.serial);

        let invalid = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            futures_executor::block_on(
                Security::<UsesFunction, Read, RequestLifetime>::from_request(&ctx, &mut req),
            )
        }));
        assert!(invalid.is_err());
        assert!(ctx.resolution_stack().is_empty());

        assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 2);
        assert_eq!(
            *trace.events.lock(),
            [
                "setup orders:read",
                "setup orders:admin",
                "cleanup orders:admin",
                "cleanup orders:read",
            ]
        );
        let reacquired = futures_executor::block_on(
            Security::<UsesFunction, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_ne!(read.0.0.serial, reacquired.0.0.serial);
        assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 1);
    }

    #[derive(Clone)]
    struct PendingAuth;

    impl FromDependency for PendingAuth {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let _resource =
                DependsCleanup::<Managed, FunctionScope>::from_request(ctx, req).await?;
            std::future::pending().await
        }
    }

    #[test]
    fn cancelled_auth_keeps_cleanup_and_does_not_leak_scopes_or_resolution_frames() {
        let (ctx, trace) = context();
        let mut req = request();
        let mut future = Box::pin(Security::<PendingAuth, Read>::from_request(&ctx, &mut req));
        let mut task = Context::from_waker(Waker::noop());
        assert!(matches!(future.as_mut().poll(&mut task), Poll::Pending));
        drop(future);
        assert!(ctx.security_scopes().scopes.is_empty());
        assert!(ctx.resolution_stack().is_empty());
        assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 1);
        assert_eq!(
            *trace.events.lock(),
            ["setup orders:read", "cleanup orders:read"]
        );
        let sibling = futures_executor::block_on(
            Security::<Captured, Admin>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(sibling.required.scopes, ["orders:admin"]);
    }

    #[test]
    fn scope_tokens_follow_rfc6749_ascii_grammar() {
        validate_scope_tokens(["orders:read", "!", "#[", "]~"]);
        for invalid in ["", "read write", "read\t", "read\n", "read\r", "\u{7f}", "é", "\"", "\\"] {
            assert!(
                std::panic::catch_unwind(|| validate_scope_tokens([invalid])).is_err(),
                "accepted invalid scope {invalid:?}"
            );
        }
    }

    #[test]
    fn metadata_unions_nested_oauth_scopes_without_changing_http_requirements() {
        let mut oauth = SecurityMetadata::new("Accounts", SecurityScheme::password("/token"));
        oauth.scopes = vec!["profile".into(), "orders:admin".into()];
        oauth.required = false;
        let metadata = with_required_scopes::<ReadAndProfile>(Some(oauth)).unwrap();
        assert_eq!(
            metadata.scopes,
            ["orders:read", "profile", "orders:admin"]
        );
        assert!(!metadata.required);

        let basic = SecurityMetadata::new("Basic", SecurityScheme::basic());
        let metadata = with_required_scopes::<Read>(Some(basic)).unwrap();
        assert!(metadata.scopes.is_empty());
        assert!(with_required_scopes::<Read>(None).is_none());
    }

    struct InvalidScopes;
    impl SecurityScopeConfig for InvalidScopes {
        const SCOPES: &'static [&'static str] = &["read write"];
    }

    #[test]
    fn invalid_scope_declarations_fail_before_provider_work_and_metadata() {
        let (ctx, trace) = context();
        let mut req = request();
        let invalid = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            futures_executor::block_on(
                Security::<Captured, InvalidScopes>::from_request(&ctx, &mut req),
            )
        }));
        assert!(invalid.is_err());
        assert_eq!(trace.calls.load(Ordering::SeqCst), 0);
        assert!(ctx.resolution_stack().is_empty());
        assert!(std::panic::catch_unwind(|| {
            Security::<Captured, InvalidScopes>::security_metadata()
        })
        .is_err());
    }
}
