//! Integration tests for OpenAPI document generation.
//!
//! This test suite covers:
//! - Path generation with various parameter types
//! - Schema deduplication
//! - Request body and response handling
//! - Security scheme integration
//! - Validation against OpenAPI 3.1 spec

use fastapi_openapi::{OpenApiBuilder, ParameterLocation, Schema, SchemaRegistry};
use fastapi_router::Route;
use fastapi_types::Method;

#[test]
fn integer_range_schema_preserves_values_above_binary64_precision() {
    use fastapi_openapi::JsonSchema as _;

    #[allow(dead_code)]
    #[derive(fastapi_macros::JsonSchema)]
    struct LedgerRange {
        #[validate(range(ge = 9007199254740993, le = 9007199254740995))]
        amount: u64,
    }

    let input = serde_json::to_value(LedgerRange::input_schema()).unwrap();
    assert_eq!(
        input["properties"]["amount"]["minimum"],
        9_007_199_254_740_993u64
    );
    assert_eq!(
        input["properties"]["amount"]["maximum"],
        9_007_199_254_740_995u64
    );
}

#[test]
fn signed_exclusive_range_schema_preserves_adjacent_integer_bounds() {
    use fastapi_openapi::JsonSchema as _;

    #[allow(dead_code)]
    #[derive(fastapi_macros::JsonSchema)]
    struct SignedRange {
        #[validate(range(gt = -9007199254740995, lt = -9007199254740993))]
        amount: i64,
    }

    let input = serde_json::to_value(SignedRange::input_schema()).unwrap();
    assert_eq!(
        input["properties"]["amount"]["exclusiveMinimum"],
        -9_007_199_254_740_995i64
    );
    assert_eq!(
        input["properties"]["amount"]["exclusiveMaximum"],
        -9_007_199_254_740_993i64
    );
}

#[test]
fn full_width_range_schema_round_trips_with_real_serde_values() {
    use fastapi_openapi::JsonSchema as _;

    #[derive(serde::Serialize, serde::Deserialize, fastapi_macros::JsonSchema)]
    struct WideNumbers {
        #[validate(range(
            ge = 18446744073709551615u64,
            le = 340282366920938463463374607431768211455u128
        ))]
        unsigned: u128,
        #[validate(range(ge = -170141183460469231731687303715884105728i128, le = 170141183460469231731687303715884105727i128))]
        signed: i128,
    }

    let model = WideNumbers {
        unsigned: u128::MAX,
        signed: i128::MIN,
    };
    let wire = serde_json::to_string(&model).unwrap();
    assert!(wire.contains(&u128::MAX.to_string()));
    assert!(wire.contains(&i128::MIN.to_string()));
    let decoded: WideNumbers = serde_json::from_str(&wire).unwrap();
    assert_eq!(decoded.unsigned, u128::MAX);
    assert_eq!(decoded.signed, i128::MIN);

    for schema in [WideNumbers::input_schema(), WideNumbers::output_schema()] {
        let json = serde_json::to_value(schema).unwrap();
        assert_eq!(json["properties"]["unsigned"]["minimum"], u64::MAX);
        assert_eq!(
            json["properties"]["unsigned"]["maximum"].to_string(),
            u128::MAX.to_string()
        );
        assert_eq!(
            json["properties"]["signed"]["minimum"].to_string(),
            i128::MIN.to_string()
        );
        assert_eq!(
            json["properties"]["signed"]["maximum"].to_string(),
            i128::MAX.to_string()
        );
        let decoded: Schema = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    }
}

#[test]
fn float_range_schema_uses_the_declared_source_precision() {
    use fastapi_openapi::JsonSchema as _;

    #[derive(serde::Serialize, serde::Deserialize, fastapi_macros::JsonSchema)]
    struct Measurement {
        #[validate(range(ge = 0.1f32, le = 0.1f64))]
        value: f32,
    }

    let wire = serde_json::to_string(&Measurement { value: 0.1 }).unwrap();
    let payload: serde_json::Value = serde_json::from_str(&wire).unwrap();
    let schema = serde_json::to_value(Measurement::input_schema()).unwrap();
    assert_eq!(schema["properties"]["value"]["minimum"], payload["value"]);
    assert_eq!(schema["properties"]["value"]["maximum"], payload["value"]);
}

fn assert_exact_json_round_trip<T>(value: &T)
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let json = serde_json::to_value(value).unwrap();
    let decoded: T = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), json);
    let wire = serde_json::to_string(value).unwrap();
    let decoded: T = serde_json::from_str(&wire).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), json);
}

fn full_width_constraints() -> fastapi_openapi::SchemaConstraints {
    fastapi_openapi::SchemaConstraints {
        minimum: Some(i128::MIN.to_string().parse().unwrap()),
        maximum: Some(u128::MAX.to_string().parse().unwrap()),
        exclusive_minimum: Some((i128::MIN + 1).to_string().parse().unwrap()),
        exclusive_maximum: Some((u128::MAX - 1).to_string().parse().unwrap()),
        multiple_of: Some(u128::MAX.to_string().parse().unwrap()),
        ..fastapi_openapi::SchemaConstraints::default()
    }
}

#[test]
fn wide_schema_numbers_survive_nested_graphs_from_values_and_strings() {
    use fastapi_openapi::{DefinitionsSchema, ObjectSchema, RefSchema};
    use std::collections::HashMap;

    let bounded = Schema::integer(None).with_constraints(full_width_constraints());
    let schemas = [
        bounded.clone(),
        Schema::array(bounded.clone()),
        Schema::tuple(vec![bounded.clone(), Schema::Boolean(false)]),
        Schema::one_of(vec![bounded.clone(), Schema::string()]),
        Schema::any_of(vec![bounded.clone(), Schema::Boolean(true)]),
        Schema::all_of(vec![bounded.clone()]).with_constraints(full_width_constraints()),
        Schema::Object(ObjectSchema {
            additional_properties: Some(Box::new(bounded.clone())),
            ..ObjectSchema::default()
        }),
        Schema::WithDefinitions(DefinitionsSchema {
            definitions: HashMap::from([("Wide".into(), bounded)]),
            schema: Box::new(Schema::Ref(RefSchema {
                reference: "#/$defs/Wide".into(),
            })),
        }),
    ];
    for schema in schemas {
        assert_exact_json_round_trip(&schema);
    }
}

#[test]
fn public_flattened_schema_structs_preserve_wide_numbers() {
    use fastapi_openapi::{AllOfSchema, PrimitiveSchema, SchemaType};

    let primitive = PrimitiveSchema {
        schema_type: SchemaType::Integer,
        format: None,
        nullable: false,
        constraints: full_width_constraints(),
    };
    assert_exact_json_round_trip(&primitive);
    let intersection = AllOfSchema {
        all_of: vec![Schema::Primitive(primitive)],
        constraints: full_width_constraints(),
    };
    assert_exact_json_round_trip(&intersection);
}

#[test]
fn openapi_documents_preserve_full_width_component_constraints() {
    let mut builder = OpenApiBuilder::new("Wide numbers", "1.0.0");
    builder.registry().register(
        "Wide",
        Schema::integer(None).with_constraints(full_width_constraints()),
    );
    let document = builder.build();
    assert_exact_json_round_trip(&document);
}

// ============================================================================
// PATH GENERATION TESTS
// ============================================================================

mod path_generation {
    use super::*;

    #[test]
    fn static_path_generates_correct_path_item() {
        let route = Route::new(Method::Get, "/users")
            .operation_id("list_users")
            .summary("List all users");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        assert!(doc.paths.contains_key("/users"));
        let path_item = &doc.paths["/users"];
        assert!(path_item.get.is_some());

        let op = path_item.get.as_ref().unwrap();
        assert_eq!(op.operation_id.as_deref(), Some("list_users"));
        assert_eq!(op.summary.as_deref(), Some("List all users"));
    }

    #[test]
    fn path_with_string_parameter() {
        let route =
            Route::new(Method::Get, "/users/{username}").operation_id("get_user_by_username");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let path_item = &doc.paths["/users/{username}"];
        let op = path_item.get.as_ref().unwrap();

        assert_eq!(op.parameters.len(), 1);
        assert_eq!(op.parameters[0].name, "username");
        assert!(matches!(op.parameters[0].location, ParameterLocation::Path));
        assert!(op.parameters[0].required);
    }

    #[test]
    fn path_with_integer_parameter() {
        let route = Route::new(Method::Get, "/users/{id:int}").operation_id("get_user_by_id");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        assert!(!doc.paths.contains_key("/users/{id:int}"));
        let op = doc.paths["/users/{id}"].get.as_ref().unwrap();
        assert_eq!(op.parameters.len(), 1);
        assert_eq!(op.parameters[0].name, "id");
        assert!(matches!(op.parameters[0].location, ParameterLocation::Path));
        assert!(op.parameters[0].required);

        // Check schema is integer
        let json = serde_json::to_string(&op.parameters[0]).unwrap();
        assert!(json.contains(r#""type":"integer""#));
        assert!(json.contains(r#""format":"int64""#));
    }

    #[test]
    fn path_with_uuid_parameter() {
        let route = Route::new(Method::Get, "/items/{item_id:uuid}").operation_id("get_item");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        assert!(!doc.paths.contains_key("/items/{item_id:uuid}"));
        let op = doc.paths["/items/{item_id}"].get.as_ref().unwrap();
        assert_eq!(op.parameters.len(), 1);
        assert_eq!(op.parameters[0].name, "item_id");
        assert!(matches!(op.parameters[0].location, ParameterLocation::Path));
        assert!(op.parameters[0].required);
        let json = serde_json::to_string(&op.parameters[0]).unwrap();
        assert!(json.contains(r#""type":"string""#));
        assert!(json.contains(r#""format":"uuid""#));
    }

    #[test]
    fn path_with_multiple_parameters() {
        let route = Route::new(Method::Get, "/users/{user_id:int}/posts/{post_id:int}")
            .operation_id("get_user_post");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        assert!(
            !doc.paths
                .contains_key("/users/{user_id:int}/posts/{post_id:int}")
        );
        let op = doc.paths["/users/{user_id}/posts/{post_id}"]
            .get
            .as_ref()
            .unwrap();

        assert_eq!(op.parameters.len(), 2);
        assert_eq!(op.parameters[0].name, "user_id");
        assert_eq!(op.parameters[1].name, "post_id");
        for parameter in &op.parameters {
            assert!(matches!(parameter.location, ParameterLocation::Path));
            assert!(parameter.required);
            let json = serde_json::to_string(parameter).unwrap();
            assert!(json.contains(r#""type":"integer""#));
            assert!(json.contains(r#""format":"int64""#));
        }
    }

    #[test]
    fn wildcard_path_parameter() {
        let route = Route::new(Method::Get, "/files/{*filepath}").operation_id("get_file");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        assert!(!doc.paths.contains_key("/files/{*filepath}"));
        let op = doc.paths["/files/{filepath}"].get.as_ref().unwrap();
        assert_eq!(op.parameters.len(), 1);
        assert_eq!(op.parameters[0].name, "filepath");
        assert!(matches!(op.parameters[0].location, ParameterLocation::Path));
        assert!(op.parameters[0].required);

        // Wildcard is a string type
        let json = serde_json::to_string(&op.parameters[0]).unwrap();
        assert!(json.contains(r#""type":"string""#));
    }

    #[test]
    fn multiple_methods_on_same_path() {
        let get_route = Route::new(Method::Get, "/items").operation_id("list_items");
        let post_route = Route::new(Method::Post, "/items").operation_id("create_item");
        let put_route = Route::new(Method::Put, "/items/{id:int}").operation_id("update_item");
        let delete_route =
            Route::new(Method::Delete, "/items/{id:int}").operation_id("delete_item");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_routes(&[get_route, post_route, put_route, delete_route]);
        let doc = builder.build();

        // Check /items has GET and POST
        let items_path = &doc.paths["/items"];
        assert!(items_path.get.is_some());
        assert!(items_path.post.is_some());
        assert_eq!(
            items_path.get.as_ref().unwrap().operation_id.as_deref(),
            Some("list_items")
        );
        assert_eq!(
            items_path.post.as_ref().unwrap().operation_id.as_deref(),
            Some("create_item")
        );

        // Check /items/{id} has PUT and DELETE
        assert!(!doc.paths.contains_key("/items/{id:int}"));
        let item_path = &doc.paths["/items/{id}"];
        assert!(item_path.put.is_some());
        assert!(item_path.delete.is_some());
        for operation in [
            item_path.put.as_ref().unwrap(),
            item_path.delete.as_ref().unwrap(),
        ] {
            assert_eq!(operation.parameters.len(), 1);
            assert_eq!(operation.parameters[0].name, "id");
            assert!(matches!(
                operation.parameters[0].location,
                ParameterLocation::Path
            ));
            assert!(operation.parameters[0].required);
            let json = serde_json::to_string(&operation.parameters[0]).unwrap();
            assert!(json.contains(r#""type":"integer""#));
            assert!(json.contains(r#""format":"int64""#));
        }
    }
}

// ============================================================================
// SCHEMA DEDUPLICATION TESTS
// ============================================================================

mod schema_deduplication {
    use super::*;

    #[test]
    fn registry_deduplicates_same_schema() {
        let mut registry = SchemaRegistry::new();

        // Register the same schema twice
        let ref1 = registry.register("User", Schema::string());
        let ref2 = registry.register("User", Schema::integer(Some("int64")));

        // Both should get the same $ref
        let json1 = serde_json::to_string(&ref1).unwrap();
        let json2 = serde_json::to_string(&ref2).unwrap();

        assert!(json1.contains("#/components/schemas/User"));
        assert!(json2.contains("#/components/schemas/User"));

        // But the schema should be the first one registered
        let schemas = registry.into_schemas();
        assert_eq!(schemas.len(), 1);
    }

    #[test]
    fn registry_handles_multiple_schemas() {
        let mut registry = SchemaRegistry::new();

        registry.register("User", Schema::string());
        registry.register("Item", Schema::integer(None));
        registry.register("Order", Schema::boolean());

        let schemas = registry.into_schemas();
        assert_eq!(schemas.len(), 3);
        assert!(schemas.contains_key("User"));
        assert!(schemas.contains_key("Item"));
        assert!(schemas.contains_key("Order"));
    }

    #[test]
    fn builder_includes_registry_schemas_in_components() {
        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");

        builder.registry().register("User", Schema::string());
        builder.registry().register("Item", Schema::integer(None));

        let doc = builder.build();

        assert!(doc.components.is_some());
        let components = doc.components.as_ref().unwrap();
        assert!(components.schemas.contains_key("User"));
        assert!(components.schemas.contains_key("Item"));
    }

    #[test]
    fn explicit_schemas_override_registry() {
        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");

        // Register via registry
        builder.registry().register("User", Schema::string());

        // Override with explicit schema
        let builder = builder.schema("User", Schema::boolean());

        let doc = builder.build();
        let components = doc.components.as_ref().unwrap();

        // Should be boolean (explicit), not string (registry)
        let json = serde_json::to_string(&components.schemas["User"]).unwrap();
        assert!(json.contains(r#""type":"boolean""#));
    }
}

// ============================================================================
// REQUEST BODY TESTS
// ============================================================================

mod request_body {
    use super::*;

    #[test]
    fn route_with_json_request_body() {
        let route = Route::new(Method::Post, "/users")
            .operation_id("create_user")
            .request_body("CreateUserRequest", "application/json", true);

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let op = doc.paths["/users"].post.as_ref().unwrap();
        let body = op.request_body.as_ref().expect("Should have request body");

        assert!(body.required);
        assert!(body.content.contains_key("application/json"));

        let json = serde_json::to_string(body).unwrap();
        assert!(json.contains("CreateUserRequest"));
    }

    #[test]
    fn route_with_form_request_body() {
        let route = Route::new(Method::Post, "/upload")
            .operation_id("upload_file")
            .request_body("FileUpload", "multipart/form-data", true);

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let op = doc.paths["/upload"].post.as_ref().unwrap();
        let body = op.request_body.as_ref().unwrap();

        assert!(body.content.contains_key("multipart/form-data"));
    }

    #[test]
    fn route_with_optional_request_body() {
        let route = Route::new(Method::Patch, "/users/{id:int}")
            .operation_id("update_user")
            .request_body("UpdateUserRequest", "application/json", false);

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        assert!(!doc.paths.contains_key("/users/{id:int}"));
        let op = doc.paths["/users/{id}"].patch.as_ref().unwrap();
        assert_eq!(op.parameters.len(), 1);
        assert_eq!(op.parameters[0].name, "id");
        assert!(matches!(op.parameters[0].location, ParameterLocation::Path));
        assert!(op.parameters[0].required);
        let json = serde_json::to_string(&op.parameters[0]).unwrap();
        assert!(json.contains(r#""type":"integer""#));
        assert!(json.contains(r#""format":"int64""#));
        let body = op.request_body.as_ref().unwrap();

        assert!(!body.required);
    }

    #[test]
    fn route_without_request_body() {
        let route = Route::new(Method::Get, "/users").operation_id("list_users");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let op = doc.paths["/users"].get.as_ref().unwrap();
        assert!(op.request_body.is_none());
    }
}

// ============================================================================
// RESPONSE TESTS
// ============================================================================

mod responses {
    use super::*;

    #[test]
    fn default_200_response_is_added() {
        let route = Route::new(Method::Get, "/health").operation_id("health_check");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let op = doc.paths["/health"].get.as_ref().unwrap();
        assert!(op.responses.contains_key("200"));
        assert_eq!(op.responses["200"].description, "Successful response");
    }
}

// ============================================================================
// METADATA TESTS
// ============================================================================

mod metadata {
    use super::*;

    #[test]
    fn route_tags_are_preserved() {
        let route = Route::new(Method::Get, "/users")
            .operation_id("list_users")
            .tag("users")
            .tag("admin");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let op = doc.paths["/users"].get.as_ref().unwrap();
        assert!(op.tags.contains(&"users".to_string()));
        assert!(op.tags.contains(&"admin".to_string()));
    }

    #[test]
    fn deprecated_flag_is_preserved() {
        let route = Route::new(Method::Get, "/v1/users")
            .operation_id("list_users_v1")
            .deprecated();

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let op = doc.paths["/v1/users"].get.as_ref().unwrap();
        assert!(op.deprecated);
    }

    #[test]
    fn empty_operation_id_becomes_none() {
        let route = Route::new(Method::Get, "/test").operation_id("");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let op = doc.paths["/test"].get.as_ref().unwrap();
        assert!(op.operation_id.is_none());
    }

    #[test]
    fn builder_sets_api_metadata() {
        let doc = OpenApiBuilder::new("My API", "2.0.0")
            .description("A comprehensive API")
            .server("https://api.example.com", Some("Production".to_string()))
            .server("https://staging.example.com", Some("Staging".to_string()))
            .tag("users", Some("User management".to_string()))
            .tag("items", Some("Item operations".to_string()))
            .build();

        assert_eq!(doc.openapi, "3.1.0");
        assert_eq!(doc.info.title, "My API");
        assert_eq!(doc.info.version, "2.0.0");
        assert_eq!(doc.info.description.as_deref(), Some("A comprehensive API"));
        assert_eq!(doc.servers.len(), 2);
        assert_eq!(doc.servers[0].url, "https://api.example.com");
        assert_eq!(doc.tags.len(), 2);
    }
}

// ============================================================================
// SERIALIZATION TESTS
// ============================================================================

mod serialization {
    use super::*;

    #[test]
    fn openapi_document_serializes_to_valid_json() {
        let route = Route::new(Method::Get, "/users/{id:int}")
            .operation_id("get_user")
            .summary("Get a user by ID")
            .description("Returns a single user")
            .tag("users")
            .deprecated();

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0")
            .description("API for testing")
            .server("https://api.example.com", None);

        builder.add_route(&route);
        let doc = builder.build();

        let json = serde_json::to_string_pretty(&doc).unwrap();

        // Verify it's valid JSON that can be parsed back
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["openapi"], "3.1.0");
        assert_eq!(parsed["info"]["title"], "Test API");
        assert_eq!(parsed["info"]["version"], "1.0.0");
    }

    #[test]
    fn operation_uses_camel_case_for_openapi_compliance() {
        let route = Route::new(Method::Post, "/users")
            .operation_id("create_user")
            .request_body("CreateUser", "application/json", true);

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let json = serde_json::to_string(&doc).unwrap();

        // Check camelCase field names per OpenAPI spec
        assert!(json.contains(r#""operationId""#));
        assert!(json.contains(r#""requestBody""#));
    }

    #[test]
    fn empty_fields_are_omitted() {
        let doc = OpenApiBuilder::new("Test API", "1.0.0").build();
        let json = serde_json::to_string(&doc).unwrap();

        // These should be omitted when empty
        assert!(!json.contains("servers"));
        assert!(!json.contains("components"));
        assert!(!json.contains("tags"));
        assert!(!json.contains("paths"));
        assert!(!json.contains("security"));
    }

    #[test]
    fn false_deprecated_is_omitted() {
        let route = Route::new(Method::Get, "/test").operation_id("test_endpoint");

        let mut builder = OpenApiBuilder::new("Test API", "1.0.0");
        builder.add_route(&route);
        let doc = builder.build();

        let json = serde_json::to_string(&doc).unwrap();
        // deprecated: false should be omitted
        assert!(!json.contains("deprecated"));
    }
}

// ============================================================================
// FULL INTEGRATION TEST
// ============================================================================

#[test]
fn full_api_document_generation() {
    // Create routes for a simple CRUD API
    let routes = vec![
        Route::new(Method::Get, "/users")
            .operation_id("list_users")
            .summary("List all users")
            .tag("users"),
        Route::new(Method::Post, "/users")
            .operation_id("create_user")
            .summary("Create a new user")
            .tag("users")
            .request_body("CreateUserRequest", "application/json", true),
        Route::new(Method::Get, "/users/{id:int}")
            .operation_id("get_user")
            .summary("Get a user by ID")
            .tag("users"),
        Route::new(Method::Put, "/users/{id:int}")
            .operation_id("update_user")
            .summary("Update a user")
            .tag("users")
            .request_body("UpdateUserRequest", "application/json", true),
        Route::new(Method::Delete, "/users/{id:int}")
            .operation_id("delete_user")
            .summary("Delete a user")
            .tag("users"),
    ];

    let mut builder = OpenApiBuilder::new("User Management API", "1.0.0")
        .description("API for managing users")
        .server("https://api.example.com/v1", Some("Production".to_string()))
        .tag("users", Some("User operations".to_string()));

    // Register schemas
    builder.registry().register(
        "CreateUserRequest",
        Schema::object(
            [
                ("name".to_string(), Schema::string()),
                ("email".to_string(), Schema::string()),
            ]
            .into_iter()
            .collect(),
            vec!["name".to_string(), "email".to_string()],
        ),
    );

    builder.registry().register(
        "UpdateUserRequest",
        Schema::object(
            [
                ("name".to_string(), Schema::string()),
                ("email".to_string(), Schema::string()),
            ]
            .into_iter()
            .collect(),
            vec![],
        ),
    );

    builder.add_routes(&routes);
    let doc = builder.build();

    // Verify document structure
    assert_eq!(doc.openapi, "3.1.0");
    assert_eq!(doc.info.title, "User Management API");
    assert_eq!(doc.paths.len(), 2); // /users and /users/{id}

    // Verify /users has GET and POST
    let users_path = &doc.paths["/users"];
    assert!(users_path.get.is_some());
    assert!(users_path.post.is_some());

    // Verify /users/{id} has GET, PUT, DELETE
    assert!(!doc.paths.contains_key("/users/{id:int}"));
    let user_path = &doc.paths["/users/{id}"];
    assert!(user_path.get.is_some());
    assert!(user_path.put.is_some());
    assert!(user_path.delete.is_some());
    for operation in [
        user_path.get.as_ref().unwrap(),
        user_path.put.as_ref().unwrap(),
        user_path.delete.as_ref().unwrap(),
    ] {
        assert_eq!(operation.parameters.len(), 1);
        assert_eq!(operation.parameters[0].name, "id");
        assert!(matches!(
            operation.parameters[0].location,
            ParameterLocation::Path
        ));
        assert!(operation.parameters[0].required);
        let json = serde_json::to_string(&operation.parameters[0]).unwrap();
        assert!(json.contains(r#""type":"integer""#));
        assert!(json.contains(r#""format":"int64""#));
    }

    // Verify components/schemas
    let components = doc.components.as_ref().unwrap();
    assert!(components.schemas.contains_key("CreateUserRequest"));
    assert!(components.schemas.contains_key("UpdateUserRequest"));

    // Verify serialization works
    let json = serde_json::to_string_pretty(&doc).unwrap();
    assert!(json.len() > 100); // Should be a substantial document

    // Verify it can be parsed back
    let _: serde_json::Value = serde_json::from_str(&json).unwrap();
}

// ============================================================================
// SCHEMA EXAMPLE ATTRIBUTE TESTS
// ============================================================================

mod schema_example_tests {
    use fastapi_openapi::Example;

    #[test]
    fn example_object_serializes_value() {
        let ex = Example {
            summary: Some("Example".to_string()),
            description: None,
            value: Some(serde_json::json!({"name": "Alice", "age": 30})),
            external_value: None,
        };

        let json = serde_json::to_value(&ex).unwrap();
        assert_eq!(json["summary"], "Example");
        assert_eq!(json["value"]["name"], "Alice");
        assert_eq!(json["value"]["age"], 30);
    }
}
