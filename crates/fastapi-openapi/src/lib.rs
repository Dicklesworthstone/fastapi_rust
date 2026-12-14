//! OpenAPI 3.1 types and schema generation.
//!
//! This crate provides:
//!
//! - OpenAPI 3.1 document types
//! - JSON Schema types
//! - `JsonSchema` trait for compile-time schema generation
//!
//! # Example
//!
//! ```ignore
//! use fastapi_openapi::{OpenApiBuilder, JsonSchema};
//!
//! #[derive(JsonSchema)]
//! struct Item {
//!     id: i64,
//!     name: String,
//! }
//!
//! let spec = OpenApiBuilder::new("My API", "1.0.0")
//!     .route(&get_items_route())
//!     .build();
//! ```

#![forbid(unsafe_code)]
// Pedantic clippy lints allowed (style suggestions, not correctness issues)
#![allow(clippy::uninlined_format_args)]
#![allow(clippy::single_match)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::len_zero)]
#![allow(clippy::single_match_else)]
#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::needless_borrow)]
#![allow(clippy::field_reassign_with_default)]
#![allow(clippy::trivially_copy_pass_by_ref)]

// Absolute macro paths also resolve inside this package.
extern crate self as fastapi_openapi;

mod schema;
mod spec;

#[doc(hidden)]
pub use spec::combine_request_body_constraints;

pub use schema::{
    AllOfSchema, AnyOfSchema, ArraySchema, DefinitionsSchema, EnumSchema, JsonSchema, ObjectSchema,
    OneOfSchema, PrimitiveSchema, RefSchema, Schema, SchemaConstraints, SchemaGenerator,
    SchemaMode, SchemaType, TupleSchema,
};
pub use spec::{
    ApiKeyLocation, Components, Example, HasParamMeta, Info, MediaType, OAuthAuthorizationCodeFlow,
    OAuthClientCredentialsFlow, OAuthFlows, OAuthImplicitFlow, OAuthPasswordFlow, OpenApi,
    OpenApiBuilder, Operation, ParamMeta, Parameter, ParameterLocation, PathItem, RequestBody,
    Response, SchemaRegistry, SchemaRegistryMut, SecurityMetadata, SecurityRequirement,
    SecurityScheme, Server, Tag,
};
