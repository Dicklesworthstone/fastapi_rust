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
/// Required scopes are added to OAuth2 and OpenID Connect scheme metadata. Basic and API-key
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

    fn register_dependency_inputs(entry: crate::RouteEntry) -> crate::RouteEntry {
        Depends::<T, C>::register_dependency_inputs(entry)
    }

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
        if matches!(
            &metadata.scheme,
            SecurityScheme::OAuth2 { .. } | SecurityScheme::OpenIdConnect { .. }
        ) {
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
        CleanupFn, DependencyOverrides, DependencyScope, DependsCleanup, FromDependencyWithCleanup,
        FunctionScope, NoCache,
    };
    use crate::request::Method;
    use asupersync::Cx;
    use parking_lot::Mutex;
    use std::future::Future;
    use std::pin::Pin;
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
        let nested = futures_executor::block_on(Security::<Nested, ReadAndProfile>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        assert_eq!(nested.before.scopes, ["orders:read", "profile"]);
        assert_eq!(
            nested.child.scopes,
            ["orders:read", "profile", "orders:admin"]
        );
        assert_eq!(nested.child.scope_str, "orders:read profile orders:admin");
        assert_eq!(nested.after, nested.before);
        assert!(ctx.security_scopes().scopes.is_empty());

        let sibling =
            futures_executor::block_on(Security::<Captured, Admin>::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(sibling.required.scopes, ["orders:admin"]);
        let unscoped =
            futures_executor::block_on(Depends::<Captured>::from_request(&ctx, &mut req)).unwrap();
        assert!(unscoped.required.scopes.is_empty());
    }

    #[test]
    fn scope_sets_partition_cache_and_ignore_order_and_duplicates() {
        let (ctx, trace) = context();
        let mut req = request();
        let first = futures_executor::block_on(Security::<Captured, ReadAndProfile>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        let reordered = futures_executor::block_on(Security::<Captured, Reordered>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        assert_eq!(first.serial, reordered.serial);

        let different =
            futures_executor::block_on(Security::<Captured, Admin>::from_request(&ctx, &mut req))
                .unwrap();
        assert_ne!(first.serial, different.serial);
        let unscoped =
            futures_executor::block_on(Depends::<Captured>::from_request(&ctx, &mut req)).unwrap();
        assert_ne!(first.serial, unscoped.serial);
        assert_ne!(different.serial, unscoped.serial);
        assert_eq!(trace.calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn security_preserves_no_cache_and_function_lifetime_configuration() {
        let (ctx, trace) = context();
        let mut req = request();
        let first = futures_executor::block_on(Security::<Captured, Read, NoCache>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        let second = futures_executor::block_on(Security::<Captured, Read, NoCache>::from_request(
            &ctx, &mut req,
        ))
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
        let original =
            futures_executor::block_on(Security::<Captured, Read>::from_request(&ctx, &mut req))
                .unwrap();

        overrides.insert::<Captured, _, _>(|ctx, _req| {
            let required = ctx.security_scopes().clone();
            let serial = trace_state(ctx).calls.fetch_add(1, Ordering::SeqCst) + 100;
            async move { Ok(Captured { serial, required }) }
        });
        let read =
            futures_executor::block_on(Security::<Captured, Read>::from_request(&ctx, &mut req))
                .unwrap();
        let admin =
            futures_executor::block_on(Security::<Captured, Admin>::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(read.required.scopes, ["orders:read"]);
        assert_eq!(admin.required.scopes, ["orders:admin"]);
        assert_ne!(read.serial, admin.serial);
        let reused =
            futures_executor::block_on(Security::<Captured, Read>::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(read.serial, reused.serial);

        overrides.insert::<Captured, _, _>(|ctx, _req| {
            let required = ctx.security_scopes().clone();
            async move {
                Ok(Captured {
                    serial: 999,
                    required,
                })
            }
        });
        let replaced =
            futures_executor::block_on(Security::<Captured, Read>::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(replaced.serial, 999);
        overrides.clear();
        let restored =
            futures_executor::block_on(Security::<Captured, Read>::from_request(&ctx, &mut req))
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
            let resource = DependsCleanup::<Managed, FunctionScope>::from_request(ctx, req).await?;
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
        let read = futures_executor::block_on(Security::<UsesFunction, Read>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        let admin = futures_executor::block_on(Security::<UsesFunction, Admin>::from_request(
            &ctx, &mut req,
        ))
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
        let reacquired = futures_executor::block_on(Security::<UsesFunction, Read>::from_request(
            &ctx, &mut req,
        ))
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
        let sibling =
            futures_executor::block_on(Security::<Captured, Admin>::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(sibling.required.scopes, ["orders:admin"]);
    }

    #[test]
    fn overlapping_security_futures_keep_resolution_and_cleanup_ownership_isolated() {
        for inherited in [false, true] {
            let (ctx, trace) = context();
            let ctx = if inherited {
                ctx.with_security_scopes(Read::SCOPES)
            } else {
                ctx
            };
            let mut first_req = request();
            let mut second_req = request();
            let mut first = Box::pin(Security::<PendingAuth, Read>::from_request(
                &ctx,
                &mut first_req,
            ));
            let mut second = Box::pin(Security::<PendingAuth, Admin>::from_request(
                &ctx,
                &mut second_req,
            ));
            let mut task = Context::from_waker(Waker::noop());
            assert!(first.as_mut().poll(&mut task).is_pending());
            assert!(second.as_mut().poll(&mut task).is_pending());
            assert!(ctx.resolution_stack().is_empty());

            // Cancel the earlier future while its later sibling is still live.
            // Neither guard may pop a frame owned by the other resolution.
            drop(first);
            assert!(second.as_mut().poll(&mut task).is_pending());
            assert!(ctx.resolution_stack().is_empty());
            drop(second);
            assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 2);
            let second_scopes = if inherited {
                "orders:read orders:admin"
            } else {
                "orders:admin"
            };
            assert_eq!(
                *trace.events.lock(),
                [
                    "setup orders:read".to_owned(),
                    format!("setup {second_scopes}"),
                    format!("cleanup {second_scopes}"),
                    "cleanup orders:read".to_owned(),
                ]
            );
            assert_eq!(
                ctx.security_scopes().scope_str,
                if inherited { "orders:read" } else { "" }
            );
        }
    }

    #[derive(Clone)]
    struct RecursiveAuthorization(SecurityScopes);

    impl RecursiveAuthorization {
        fn resolve<'a>(
            ctx: &'a RequestContext,
            req: &'a mut Request,
        ) -> Pin<Box<dyn Future<Output = Result<Self, Infallible>> + Send + 'a>> {
            Box::pin(async move {
                if ctx
                    .security_scopes()
                    .scopes
                    .iter()
                    .any(|scope| scope == "orders:admin")
                {
                    return Ok(Self(ctx.security_scopes().clone()));
                }
                Security::<Self, Admin>::from_request(ctx, req)
                    .await
                    .map(Security::into_inner)
            })
        }
    }

    impl FromDependency for RecursiveAuthorization {
        type Error = Infallible;

        fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> impl Future<Output = Result<Self, Self::Error>> + Send {
            Self::resolve(ctx, req)
        }
    }

    #[test]
    fn the_same_provider_can_reenter_with_distinct_accumulated_scope_requirements() {
        let (ctx, _) = context();
        let mut req = request();
        let value = futures_executor::block_on(
            Security::<RecursiveAuthorization, Read>::from_request(&ctx, &mut req),
        )
        .unwrap();
        assert_eq!(value.0.0.scopes, ["orders:read", "orders:admin"]);
        assert!(ctx.resolution_stack().is_empty());
    }

    #[derive(Clone)]
    struct CyclicAuthorization;

    impl CyclicAuthorization {
        fn resolve<'a>(
            ctx: &'a RequestContext,
            req: &'a mut Request,
        ) -> Pin<Box<dyn Future<Output = Result<Self, Infallible>> + Send + 'a>> {
            Box::pin(async move {
                Security::<Self, Reordered>::from_request(ctx, req)
                    .await
                    .map(Security::into_inner)
            })
        }
    }

    impl FromDependency for CyclicAuthorization {
        type Error = Infallible;

        fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> impl Future<Output = Result<Self, Self::Error>> + Send {
            Self::resolve(ctx, req)
        }
    }

    #[test]
    fn equivalent_scope_sets_still_reject_real_dependency_cycles() {
        let (ctx, _) = context();
        let mut req = request();
        let cycle = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            futures_executor::block_on(
                Security::<CyclicAuthorization, ReadAndProfile>::from_request(&ctx, &mut req),
            )
        }));
        assert!(cycle.is_err());
        assert!(ctx.resolution_stack().is_empty());
        assert!(ctx.security_scopes().scopes.is_empty());
    }

    #[derive(Clone)]
    struct OuterFunction(Managed);

    impl FromDependency for OuterFunction {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let child = Security::<UsesFunction, Read>::from_request(ctx, req).await?;
            Ok(Self(child.into_inner().0))
        }
    }

    #[test]
    fn scoped_children_propagate_function_lifetimes_back_to_plain_ancestors() {
        let (ctx, trace) = context();
        let mut req = request();
        let first =
            futures_executor::block_on(Depends::<OuterFunction>::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 1);
        let second =
            futures_executor::block_on(Depends::<OuterFunction>::from_request(&ctx, &mut req))
                .unwrap();
        assert_ne!(first.0.0.serial, second.0.0.serial);
        assert_eq!(trace.calls.load(Ordering::SeqCst), 2);
        assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 1);

        let (request_ctx, request_trace) = context();
        let invalid = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            futures_executor::block_on(Depends::<OuterFunction, RequestLifetime>::from_request(
                &request_ctx,
                &mut req,
            ))
        }));
        assert!(invalid.is_err());
        assert_eq!(request_trace.calls.load(Ordering::SeqCst), 0);
        assert!(request_ctx.resolution_stack().is_empty());
    }

    #[derive(Clone)]
    struct FailedAfterAcquisition;

    impl FromDependency for FailedAfterAcquisition {
        type Error = crate::HttpError;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let _resource = DependsCleanup::<Managed, FunctionScope>::from_request(ctx, req)
                .await
                .unwrap();
            Err(crate::HttpError::forbidden())
        }
    }

    #[derive(Clone)]
    struct RecoveredAuthorization(usize);

    impl FromDependency for RecoveredAuthorization {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            assert!(
                Security::<FailedAfterAcquisition, Read>::from_request(ctx, req)
                    .await
                    .is_err()
            );
            Ok(Self(trace_state(ctx).calls.load(Ordering::SeqCst)))
        }
    }

    #[test]
    fn recovered_child_errors_preserve_ancestor_function_resource_provenance() {
        let (ctx, trace) = context();
        let mut req = request();
        let first = futures_executor::block_on(Depends::<RecoveredAuthorization>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        assert_eq!(first.0.0, 1);
        assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 1);
        let second = futures_executor::block_on(Depends::<RecoveredAuthorization>::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        assert_eq!(second.0.0, 2);
        assert_eq!(futures_executor::block_on(ctx.run_function_cleanups()), 1);
        assert_eq!(trace.events.lock().len(), 4);
        assert!(ctx.resolution_stack().is_empty());
    }

    #[derive(Clone)]
    struct RetainedBranch(RequestContext);

    impl FromDependency for RetainedBranch {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            _req: &mut Request,
        ) -> Result<Self, Self::Error> {
            Ok(Self(ctx.clone()))
        }
    }

    #[derive(Clone)]
    struct CapturesChildBranch(RequestContext);

    impl FromDependency for CapturesChildBranch {
        type Error = Infallible;

        async fn from_dependency(
            ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let branch = Security::<RetainedBranch, Read, NoCache>::from_request(ctx, req).await?;
            // Public stack inspection still detects the active provider by type,
            // while internal cycle detection additionally distinguishes scopes.
            assert!(
                branch
                    .0
                    .0
                    .resolution_stack()
                    .check_cycle::<Self>("CapturesChildBranch")
                    .is_some()
            );
            assert_eq!(branch.0.0.resolution_stack().depth(), 1);
            Ok(Self(branch.into_inner().0))
        }
    }

    #[test]
    fn retained_contexts_retire_completed_ancestors_without_false_cycles_or_lifetimes() {
        let (ctx, trace) = context();
        let mut req = request();
        let original = futures_executor::block_on(Security::<
            CapturesChildBranch,
            Read,
            RequestLifetime,
        >::from_request(&ctx, &mut req))
        .unwrap();
        let retained = original.into_inner().0;
        assert!(retained.resolution_stack().is_empty());
        assert!(
            retained
                .resolution_stack()
                .check_cycle::<CapturesChildBranch>("CapturesChildBranch")
                .is_none()
        );

        // An uncached re-entry with the same provider and scope key must not
        // collide with the already completed parent stored in this snapshot.
        let next = futures_executor::block_on(
            Security::<CapturesChildBranch, Read, NoCache>::from_request(&retained, &mut req),
        )
        .unwrap();
        assert!(next.0.0.resolution_stack().is_empty());

        // The retired request-lifetime ancestor must also stop prohibiting
        // newly acquired function resources in this later resolution.
        let resource = futures_executor::block_on(Security::<UsesFunction, Admin>::from_request(
            &retained, &mut req,
        ))
        .unwrap();
        assert_eq!(resource.0.0.serial, 1);
        assert_eq!(
            futures_executor::block_on(retained.run_function_cleanups()),
            1
        );
        assert_eq!(trace.calls.load(Ordering::SeqCst), 1);
        // The normally cached parent owns a context clone; clear request caches
        // through their actual lifecycle owner rather than leaving a cycle.
        futures_executor::block_on(ctx.run_request_cleanups());
    }

    #[test]
    fn scope_tokens_follow_rfc6749_ascii_grammar() {
        validate_scope_tokens(["orders:read", "!", "#[", "]~"]);
        for invalid in [
            "",
            "read write",
            "read\t",
            "read\n",
            "read\r",
            "\u{7f}",
            "é",
            "\"",
            "\\",
        ] {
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
        assert_eq!(metadata.scopes, ["orders:read", "profile", "orders:admin"]);
        assert!(!metadata.required);

        let basic = SecurityMetadata::new("Basic", SecurityScheme::basic());
        let metadata = with_required_scopes::<Read>(Some(basic)).unwrap();
        assert!(metadata.scopes.is_empty());
        assert!(with_required_scopes::<Read>(None).is_none());
    }

    #[test]
    fn metadata_unions_openid_connect_scope_requirements() {
        let mut openid = SecurityMetadata::new(
            "Identity",
            SecurityScheme::open_id_connect("https://id.example/.well-known/openid-configuration"),
        );
        openid.scopes = vec!["openid".into(), "profile".into()];
        openid.required = false;
        let metadata = with_required_scopes::<ReadAndProfile>(Some(openid)).unwrap();
        assert_eq!(metadata.scopes, ["orders:read", "profile", "openid"]);
        assert!(!metadata.required);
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
            futures_executor::block_on(Security::<Captured, InvalidScopes>::from_request(
                &ctx, &mut req,
            ))
        }));
        assert!(invalid.is_err());
        assert_eq!(trace.calls.load(Ordering::SeqCst), 0);
        assert!(ctx.resolution_stack().is_empty());
        assert!(
            std::panic::catch_unwind(|| {
                Security::<Captured, InvalidScopes>::security_metadata()
            })
            .is_err()
        );
    }
}
