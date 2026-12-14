//! Validation for explicitly registered routes.
//!
//! The application supplies its route collection directly. Registration never
//! depends on global state, platform-specific linker sections, or symbol order.

use crate::{InvalidRouteError, Route};
use std::collections::HashSet;

/// Validate a route pattern before exposing it through dispatch or OpenAPI.
///
/// Nonempty paths must start with `/`. Empty paths are permitted for child
/// routers mounted at a prefix. Parameters occupy an entire segment and use
/// ASCII identifier names (`[A-Za-z_][A-Za-z0-9_]*`). Supported converters are
/// `str`, `int`, `float`, `uuid`, and `path`; `{*name}` is the catch-all shorthand.
/// Names must be unique within the path, and catch-alls must be final, with no
/// trailing separator. Literal Unicode paths and the existing repeated-slash
/// behavior are preserved.
pub fn validate_route_path(path: &str) -> Result<(), InvalidRouteError> {
    if !path.is_empty() && !path.starts_with('/') {
        return Err(InvalidRouteError::new(
            path,
            "nonempty route paths must start with '/'",
        ));
    }

    let mut names = HashSet::new();
    let mut segments = path.split('/').peekable();
    while let Some(segment) = segments.next() {
        if !segment.contains(['{', '}']) {
            continue;
        }
        let Some(inner) = segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return Err(InvalidRouteError::new(
                path,
                format!("parameter braces must enclose a complete segment: '{segment}'"),
            ));
        };
        if inner.contains(['{', '}']) {
            return Err(InvalidRouteError::new(
                path,
                format!("nested or repeated parameter braces in segment '{segment}'"),
            ));
        }

        let (name, catch_all) = if let Some(name) = inner.strip_prefix('*') {
            (name, true)
        } else if let Some((name, converter)) = inner.split_once(':') {
            if !matches!(converter, "str" | "int" | "float" | "uuid" | "path") {
                return Err(InvalidRouteError::new(
                    path,
                    format!(
                        "unknown converter '{converter}' for parameter '{name}'; expected str, int, float, uuid, or path"
                    ),
                ));
            }
            (name, converter == "path")
        } else {
            (inner, false)
        };

        let mut bytes = name.bytes();
        if !bytes
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
            || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(InvalidRouteError::new(
                path,
                format!("invalid parameter name '{name}'; expected [A-Za-z_][A-Za-z0-9_]*"),
            ));
        }
        if !names.insert(name) {
            return Err(InvalidRouteError::new(
                path,
                format!("duplicate path parameter '{name}'"),
            ));
        }
        if catch_all && segments.peek().is_some() {
            return Err(InvalidRouteError::new(
                path,
                format!("wildcard '{{*{name}}}' or '{{{name}:path}}' must be the final segment"),
            ));
        }
    }
    Ok(())
}

/// Public route fields can be changed after construction. Reject stale capture
/// metadata instead of dispatching one contract while documenting another.
pub(crate) fn validate_route(route: &Route) -> Result<(), InvalidRouteError> {
    validate_route_path(&route.path)?;
    let expected = crate::trie::extract_path_params(&route.path);
    if expected.len() != route.path_params.len() {
        return Err(InvalidRouteError::new(
            &route.path,
            format!(
                "path parameter metadata has {} entries, but the path declares {}",
                route.path_params.len(),
                expected.len()
            ),
        ));
    }
    for (expected, actual) in expected.iter().zip(&route.path_params) {
        if expected.name != actual.name || expected.converter != actual.converter {
            return Err(InvalidRouteError::new(
                &route.path,
                format!(
                    "path parameter metadata must follow path order and converters: expected '{}' ({:?}), found '{}' ({:?})",
                    expected.name, expected.converter, actual.name, actual.converter
                ),
            ));
        }
    }
    Ok(())
}
