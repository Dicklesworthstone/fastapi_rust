//! Typed JSON argument planning shared by route and dependency macros.

use super::{FromRequest, Json, JsonBodyFields, JsonExtractError, Valid, ValidExtractError};
use crate::{Request, RequestContext, RouteEntry, ValidationErrors};
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use std::marker::PhantomData;
use std::ops::Deref;

/// Conversions belonging to one concrete JSON extractor.
#[doc(hidden)]
pub struct JsonBodyContract<T: FromRequest> {
    pub required: bool,
    pub field: fn(Option<Box<RawValue>>, &str) -> Result<T, JsonFieldError<T::Error>>,
    pub read_error: fn(JsonExtractError) -> T::Error,
}

#[doc(hidden)]
pub struct JsonFieldError<E> {
    pub validation: ValidationErrors,
    pub extractor: E,
}

/// JSON wrappers expose their payload and retain their rejection types.
#[doc(hidden)]
pub trait JsonBodyValue: FromRequest {
    type Model;
    fn split_json_error(error: Self::Error) -> JsonValueError;
}

#[doc(hidden)]
pub enum JsonValueError {
    Read(JsonExtractError),
    Field(ValidationErrors),
}

impl<T: DeserializeOwned> JsonBodyValue for Json<T> {
    type Model = T;
    fn split_json_error(error: Self::Error) -> JsonValueError {
        match error {
            JsonExtractError::Validation(errors) => JsonValueError::Field(*errors),
            error => JsonValueError::Read(error),
        }
    }
}

impl<T: JsonBodyValue> JsonBodyValue for Option<T> {
    type Model = T::Model;
    fn split_json_error(error: Self::Error) -> JsonValueError {
        T::split_json_error(error)
    }
}

impl<T: JsonBodyValue + Deref> JsonBodyValue for Valid<T>
where
    T::Target: crate::Validate,
{
    type Model = T::Model;
    fn split_json_error(error: Self::Error) -> JsonValueError {
        match error {
            ValidExtractError::Extract(error) => T::split_json_error(error),
            ValidExtractError::Validation(errors) => JsonValueError::Field(*errors),
        }
    }
}

impl<T: FromRequest> JsonBodyContract<T> {
    pub fn optional(self) -> JsonBodyContract<Option<T>> {
        JsonBodyContract {
            required: false,
            field: |value, name| match value {
                None => Ok(None),
                Some(value) if value.get() == "null" => Ok(None),
                value => (T::json_body_contract()
                    .expect("forwarded JSON contract")
                    .field)(value, name)
                .map(Some),
            },
            read_error: |error| {
                (T::json_body_contract()
                    .expect("forwarded JSON contract")
                    .read_error)(error)
            },
        }
    }

    pub fn validated(self) -> JsonBodyContract<Valid<T>>
    where
        T: Deref,
        T::Target: crate::Validate,
    {
        JsonBodyContract {
            required: self.required,
            field: |value, name| {
                let inner = (T::json_body_contract()
                    .expect("forwarded JSON contract")
                    .field)(value, name)
                .map_err(|error| JsonFieldError {
                    validation: error.validation,
                    extractor: ValidExtractError::Extract(error.extractor),
                })?;
                crate::Validate::validate(&*inner).map_err(|mut errors| {
                    for error in &mut errors.errors {
                        let mut location = crate::error::loc::body_field(name);
                        let relative = if error.loc.first().and_then(crate::error::LocItem::as_str)
                            == Some("body")
                        {
                            &error.loc[1..]
                        } else {
                            &error.loc[..]
                        };
                        location.extend_from_slice(relative);
                        error.loc = location;
                    }
                    JsonFieldError {
                        validation: (*errors).clone(),
                        extractor: ValidExtractError::Validation(errors),
                    }
                })?;
                Ok(Valid(inner))
            },
            read_error: |error| {
                ValidExtractError::Extract((T::json_body_contract()
                    .expect("forwarded JSON contract")
                    .read_error)(error))
            },
        }
    }
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct ParameterInfo {
    pub name: Option<&'static str>,
    pub embed: bool,
    pub json: Option<bool>,
    pub media_type: Option<&'static str>,
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct JsonBodyPlan {
    pub embedded: bool,
    pub required: bool,
}

impl JsonBodyPlan {
    pub fn new(parameters: &[ParameterInfo]) -> Self {
        let count = parameters
            .iter()
            .filter(|parameter| parameter.json.is_some())
            .count();
        let embedded = count > 1 || parameters.iter().any(|parameter| parameter.embed);
        if count != 0 {
            assert!(
                parameters.iter().all(|parameter| parameter
                    .media_type
                    .is_none_or(|media| media == "application/json")),
                "JSON body parameters cannot be combined with another body encoding"
            );
        }
        if embedded {
            for (index, parameter) in parameters.iter().enumerate() {
                if parameter.embed {
                    assert!(
                        parameter.json.is_some(),
                        "#[body] requires a JSON body value or extractor"
                    );
                }
                if parameter.json.is_some() {
                    let name = parameter.name.expect(
                        "give each shared JSON body a binding name or #[body(alias = \"field\")]",
                    );
                    assert!(
                        !parameters[..index]
                            .iter()
                            .any(|other| other.json.is_some() && other.name == Some(name)),
                        "JSON body field '{name}' is declared more than once"
                    );
                }
            }
        }
        Self {
            embedded,
            required: parameters
                .iter()
                .any(|parameter| parameter.json == Some(true)),
        }
    }
}

#[doc(hidden)]
#[derive(Default)]
pub enum JsonBodyState {
    #[default]
    Unread,
    Ready(JsonBodyFields),
    Failed,
}

/// Exact rejections remain available alongside their extractor representation.
/// Construct the latter only on failure, for existing provider conversions.
#[doc(hidden)]
pub enum ParameterError<E> {
    Extractor(E),
    Read {
        error: JsonExtractError,
        extractor: E,
    },
    Field {
        error: ValidationErrors,
        extractor: E,
    },
}

/// Normalize generic rejections before matching an uninhabited concrete error.
#[doc(hidden)]
pub fn finish_provider_parameter<T, E, O>(
    result: Result<Option<T>, ParameterError<E>>,
    original: impl FnOnce(E) -> O,
    read: impl FnOnce(JsonExtractError, E) -> O,
    field: impl FnOnce(ValidationErrors, E) -> O,
) -> Result<T, O> {
    match result {
        Ok(Some(value)) => Ok(value),
        Ok(None) => unreachable!("a failed shared parse already returned from the provider"),
        Err(ParameterError::Extractor(error)) => Err(original(error)),
        Err(ParameterError::Read { error, extractor }) => Err(read(error, extractor)),
        Err(ParameterError::Field { error, extractor }) => Err(field(error, extractor)),
    }
}

#[doc(hidden)]
pub fn collect_parameter<T, E: crate::IntoResponse + 'static>(
    result: Result<Option<T>, ParameterError<E>>,
    ctx: &RequestContext,
    req: &Request,
    errors: &mut ValidationErrors,
) -> Result<Option<T>, crate::Response> {
    fn collect<T, E: crate::IntoResponse + 'static>(
        error: E,
        ctx: &RequestContext,
        req: &Request,
        errors: &mut ValidationErrors,
    ) -> Result<Option<T>, crate::Response> {
        errors.merge(crate::app::resolve_extraction_error(ctx, req, error)?);
        Ok(None)
    }
    match result {
        Ok(value) => Ok(value),
        Err(ParameterError::Extractor(error)) => collect(error, ctx, req, errors),
        Err(ParameterError::Read { error, .. }) => collect(error, ctx, req, errors),
        Err(ParameterError::Field { error, .. }) => collect(error, ctx, req, errors),
    }
}

#[doc(hidden)]
pub struct Parameter<T, E: FromRequest> {
    map: fn(E) -> T,
    marker: PhantomData<fn() -> E>,
}

impl<T: FromRequest> Parameter<T, T> {
    pub fn extractor() -> Self {
        Self {
            map: |value| value,
            marker: PhantomData,
        }
    }
}

#[doc(hidden)]
pub trait ParameterType {
    type Extractor: FromRequest;
}

impl<T, E: FromRequest> ParameterType for Parameter<T, E> {
    type Extractor = E;
}

impl<T, E: FromRequest> Parameter<T, E> {
    pub fn info(&self, name: Option<&'static str>, embed: bool) -> ParameterInfo {
        ParameterInfo {
            name,
            embed,
            json: E::json_body_contract().map(|contract| contract.required),
            media_type: E::body_media_type(),
        }
    }

    pub async fn extract(
        &self,
        ctx: &RequestContext,
        req: &mut Request,
        state: &mut JsonBodyState,
        plan: &JsonBodyPlan,
        name: Option<&str>,
    ) -> Result<Option<T>, ParameterError<E::Error>> {
        if plan.embedded
            && let Some(contract) = E::json_body_contract()
        {
            if matches!(state, JsonBodyState::Unread) {
                *state = JsonBodyState::Failed;
                match JsonBodyFields::from_request(ctx, req, plan.required).await {
                    Ok(fields) => *state = JsonBodyState::Ready(fields),
                    Err(error) => {
                        let extractor = (contract.read_error)(error.clone());
                        return Err(ParameterError::Read { error, extractor });
                    }
                }
            }
            let JsonBodyState::Ready(fields) = state else {
                return Ok(None);
            };
            let name = name.expect("named JSON parameters were checked when the plan was built");
            return (contract.field)(fields.0.remove(name), name)
                .map(|value| Some((self.map)(value)))
                .map_err(|error| ParameterError::Field {
                    error: error.validation,
                    extractor: error.extractor,
                });
        }
        E::from_request(ctx, req)
            .await
            .map(|value| Some((self.map)(value)))
            .map_err(ParameterError::Extractor)
    }

    pub fn register_extractor(&self, entry: RouteEntry, embedded: bool) -> RouteEntry
    where
        E::Error: 'static,
    {
        let entry = entry.extractor_schema::<E>();
        if embedded && E::json_body_contract().is_some() {
            entry
        } else {
            entry.validation_error_schema::<E>()
        }
    }

    pub fn register_dependency(&self, entry: RouteEntry) -> RouteEntry
    where
        E::Error: 'static,
    {
        entry.dependency_input_schema::<E>()
    }

    pub fn register_provider_extractor(&self, entry: RouteEntry) -> RouteEntry
    where
        E::Error: 'static,
    {
        entry
            .validation_error_schema::<E>()
            .dependency_input_schema::<E>()
    }
}

/// Explicit body attributes accept existing extractors and bare models.
#[doc(hidden)]
pub trait BodyParameterFactory {
    type Parameter;
    fn body_parameter(self) -> Self::Parameter;
}

impl<T: JsonBodyValue> BodyParameterFactory for &&&PhantomData<T> {
    type Parameter = Parameter<T, T>;
    fn body_parameter(self) -> Self::Parameter {
        Parameter::extractor()
    }
}

impl<T: DeserializeOwned> BodyParameterFactory for &&PhantomData<Option<T>> {
    type Parameter = Parameter<Option<T>, Option<Json<T>>>;
    fn body_parameter(self) -> Self::Parameter {
        Parameter {
            map: |value| value.map(Json::into_inner),
            marker: PhantomData,
        }
    }
}

impl<T: DeserializeOwned> BodyParameterFactory for &PhantomData<T> {
    type Parameter = Parameter<T, Json<T>>;
    fn body_parameter(self) -> Self::Parameter {
        Parameter {
            map: Json::into_inner,
            marker: PhantomData,
        }
    }
}

#[doc(hidden)]
pub trait ValidatedBodyParameterFactory {
    type Parameter;
    fn validated_body_parameter(self) -> Self::Parameter;
}

impl<T: DeserializeOwned + crate::Validate> ValidatedBodyParameterFactory
    for &&PhantomData<Option<T>>
{
    type Parameter = Parameter<Option<T>, Option<Valid<Json<T>>>>;
    fn validated_body_parameter(self) -> Self::Parameter {
        Parameter {
            map: |value| value.map(|value| value.0.0),
            marker: PhantomData,
        }
    }
}

impl<T: DeserializeOwned + crate::Validate> ValidatedBodyParameterFactory for &PhantomData<T> {
    type Parameter = Parameter<T, Valid<Json<T>>>;
    fn validated_body_parameter(self) -> Self::Parameter {
        Parameter {
            map: |value| value.0.0,
            marker: PhantomData,
        }
    }
}

/// Route JSON models retain their mandatory schema bound.
#[doc(hidden)]
pub trait RouteJsonParameterSchema {
    type Model;
    fn register_route_json(
        self,
        entry: RouteEntry,
        plan: &JsonBodyPlan,
        name: Option<&str>,
    ) -> RouteEntry
    where
        Self::Model: fastapi_openapi::JsonSchema;
}

impl<T, E: JsonBodyValue> RouteJsonParameterSchema for &&Parameter<T, E> {
    type Model = E::Model;
    fn register_route_json(
        self,
        entry: RouteEntry,
        plan: &JsonBodyPlan,
        name: Option<&str>,
    ) -> RouteEntry
    where
        Self::Model: fastapi_openapi::JsonSchema,
    {
        let required = E::json_body_contract()
            .expect("JSON extractor contract")
            .required;
        if plan.embedded {
            entry.json_body_field_schema::<E::Model>(name.expect("validated JSON name"), required)
        } else if required {
            entry.request_schema::<E::Model>(true)
        } else {
            entry.optional_json_request_schema::<E::Model>()
        }
    }
}

impl<T, E: FromRequest> RouteJsonParameterSchema for &Parameter<T, E> {
    type Model = ();
    fn register_route_json(
        self,
        entry: RouteEntry,
        _plan: &JsonBodyPlan,
        _name: Option<&str>,
    ) -> RouteEntry {
        entry
    }
}

/// Providers may omit JsonSchema; retain their named wire shape in that case.
#[doc(hidden)]
pub trait ProviderJsonParameterSchema {
    fn register_provider_json(
        self,
        entry: RouteEntry,
        plan: &JsonBodyPlan,
        name: Option<&str>,
    ) -> RouteEntry;
}

impl<T, E: JsonBodyValue> ProviderJsonParameterSchema for &&Parameter<T, E>
where
    E::Model: fastapi_openapi::JsonSchema,
{
    fn register_provider_json(
        self,
        entry: RouteEntry,
        plan: &JsonBodyPlan,
        name: Option<&str>,
    ) -> RouteEntry {
        let required = E::json_body_contract()
            .expect("JSON extractor contract")
            .required;
        if plan.embedded {
            entry.provider_json_body_field_schema::<E::Model>(
                name.expect("validated JSON name"),
                required,
            )
        } else {
            <Json<E::Model> as crate::app::ProviderParameter>::register_parameter(entry, required)
        }
    }
}

impl<T, E: FromRequest> ProviderJsonParameterSchema for &Parameter<T, E> {
    fn register_provider_json(
        self,
        entry: RouteEntry,
        plan: &JsonBodyPlan,
        name: Option<&str>,
    ) -> RouteEntry {
        if plan.embedded
            && let Some(contract) = E::json_body_contract()
        {
            entry.provider_json_body_field_schema::<serde_json::Value>(
                name.expect("validated JSON name"),
                contract.required,
            )
        } else {
            entry
        }
    }
}

#[doc(hidden)]
pub trait OtherParameterSchema {
    fn register_other_parameter(self, entry: RouteEntry) -> RouteEntry;
}
impl<T, E: FromRequest + crate::app::ProviderParameter> OtherParameterSchema for &&Parameter<T, E> {
    fn register_other_parameter(self, entry: RouteEntry) -> RouteEntry {
        if E::json_body_contract().is_none() {
            E::register_parameter(entry, true)
        } else {
            entry
        }
    }
}
impl<T, E: FromRequest> OtherParameterSchema for &Parameter<T, E> {
    fn register_other_parameter(self, entry: RouteEntry) -> RouteEntry {
        entry
    }
}

#[doc(hidden)]
pub trait ProviderReadError<E> {
    type Output;
    fn provider_read_error(self, error: JsonExtractError, extractor: E) -> Self::Output;
}
impl<E, O: From<JsonExtractError>> ProviderReadError<E> for &&PhantomData<O> {
    type Output = O;
    fn provider_read_error(self, error: JsonExtractError, _extractor: E) -> O {
        O::from(error)
    }
}
impl<E, O: From<E>> ProviderReadError<E> for &PhantomData<O> {
    type Output = O;
    fn provider_read_error(self, _error: JsonExtractError, extractor: E) -> O {
        O::from(extractor)
    }
}

#[doc(hidden)]
pub trait ProviderFieldError<E> {
    type Output;
    fn provider_field_error(self, error: ValidationErrors, extractor: E) -> Self::Output;
}
impl<E, O: From<ValidationErrors>> ProviderFieldError<E> for &&PhantomData<O> {
    type Output = O;
    fn provider_field_error(self, error: ValidationErrors, _extractor: E) -> O {
        O::from(error)
    }
}
impl<E, O: From<E>> ProviderFieldError<E> for &PhantomData<O> {
    type Output = O;
    fn provider_field_error(self, _error: ValidationErrors, extractor: E) -> O {
        O::from(extractor)
    }
}

#[doc(hidden)]
pub trait ProviderExtractorError<P: ParameterType> {
    type Output;
    fn provider_extractor_error(
        self,
        error: <P::Extractor as FromRequest>::Error,
        parameter: &P,
    ) -> Self::Output;
}
impl<P: ParameterType, O: From<<P::Extractor as FromRequest>::Error>> ProviderExtractorError<P>
    for &&PhantomData<O>
{
    type Output = O;
    fn provider_extractor_error(
        self,
        error: <P::Extractor as FromRequest>::Error,
        _parameter: &P,
    ) -> O {
        O::from(error)
    }
}
impl<P: ParameterType, O: From<JsonExtractError> + From<ValidationErrors>> ProviderExtractorError<P>
    for &PhantomData<O>
where
    P::Extractor: JsonBodyValue,
{
    type Output = O;
    fn provider_extractor_error(
        self,
        error: <P::Extractor as FromRequest>::Error,
        _parameter: &P,
    ) -> O {
        match P::Extractor::split_json_error(error) {
            JsonValueError::Read(error) => O::from(error),
            JsonValueError::Field(error) => O::from(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Json as Incoming;
    use super::*;
    use crate::IntoResponse;
    type Payload<T> = Incoming<T>;
    type Maybe<T> = Option<Payload<T>>;
    type Checked<T> = Valid<Payload<T>>;
    #[derive(Debug, serde::Deserialize, fastapi_macros::Validate)]
    struct Item {
        #[validate(length(min = 3))]
        name: String,
        count: u128,
    }
    fn raw(value: &str) -> Option<Box<RawValue>> {
        Some(RawValue::from_string(value.to_owned()).unwrap())
    }

    #[test]
    fn unrelated_extractors_need_only_their_existing_error_conversion() {
        struct LocalError;
        struct Custom;
        impl IntoResponse for LocalError {
            fn into_response(self) -> crate::Response {
                crate::Response::no_content()
            }
        }
        impl FromRequest for Custom {
            type Error = LocalError;
            async fn from_request(
                _: &RequestContext,
                _: &mut Request,
            ) -> Result<Self, Self::Error> {
                Err(LocalError)
            }
        }
        let descriptor = Parameter::<Custom, Custom>::extractor();
        let plan = JsonBodyPlan::new(&[descriptor.info(Some("item"), false)]);
        assert!(!plan.embedded && !plan.required);
        let _: LocalError =
            (&&PhantomData::<LocalError>).provider_extractor_error(LocalError, &descriptor);
        let _: LocalError = (&&PhantomData::<LocalError>)
            .provider_read_error(JsonExtractError::Cancelled, LocalError);
        let _: LocalError =
            (&&PhantomData::<LocalError>).provider_field_error(ValidationErrors::new(), LocalError);
    }

    #[test]
    fn invalid_shared_contracts_are_rejected_before_reading_requests() {
        let payload = Parameter::<Payload<Item>, Payload<Item>>::extractor();
        let duplicate = [
            payload.info(Some("item"), false),
            payload.info(Some("item"), false),
        ];
        assert!(std::panic::catch_unwind(|| JsonBodyPlan::new(&duplicate)).is_err());
        let unnamed = [payload.info(None, false), payload.info(Some("item"), false)];
        assert!(std::panic::catch_unwind(|| JsonBodyPlan::new(&unnamed)).is_err());
        let mixed = [
            payload.info(Some("item"), false),
            ParameterInfo {
                name: Some("form"),
                embed: false,
                json: None,
                media_type: Some("application/x-www-form-urlencoded"),
            },
        ];
        assert!(std::panic::catch_unwind(|| JsonBodyPlan::new(&mixed)).is_err());
    }

    #[test]
    fn provider_conversions_prefer_exact_errors_and_preserve_wrapper_fallbacks() {
        #[derive(Debug, PartialEq)]
        enum Direct {
            Read,
            Field,
        }
        impl From<JsonExtractError> for Direct {
            fn from(_: JsonExtractError) -> Self {
                Self::Read
            }
        }
        impl From<ValidationErrors> for Direct {
            fn from(_: ValidationErrors) -> Self {
                Self::Field
            }
        }
        struct Wrapped(ValidExtractError<JsonExtractError>);
        impl From<ValidExtractError<JsonExtractError>> for Wrapped {
            fn from(error: ValidExtractError<JsonExtractError>) -> Self {
                Self(error)
            }
        }
        let descriptor = Parameter::<Checked<Item>, Checked<Item>>::extractor();
        let contract = Checked::<Item>::json_body_contract().unwrap();
        let error = (contract.field)(raw(r#"{"name":"x","count":1}"#), "item")
            .err()
            .unwrap();
        assert_eq!(
            (&&PhantomData::<Direct>).provider_field_error(error.validation, error.extractor),
            Direct::Field
        );
        let error = (contract.field)(raw(r#"{"name":7,"count":1}"#), "item")
            .err()
            .unwrap();
        let wrapped =
            (&&PhantomData::<Wrapped>).provider_field_error(error.validation, error.extractor);
        assert!(matches!(
            wrapped.0,
            ValidExtractError::Extract(JsonExtractError::Validation(_))
        ));
        let whole = ValidExtractError::Extract(JsonExtractError::Cancelled);
        assert_eq!(
            (&&PhantomData::<Direct>).provider_extractor_error(whole, &descriptor),
            Direct::Read
        );
        let whole = ValidExtractError::Validation(Box::default());
        let wrapped = (&&PhantomData::<Wrapped>).provider_extractor_error(whole, &descriptor);
        assert!(matches!(wrapped.0, ValidExtractError::Validation(_)));
    }

    #[test]
    fn field_contracts_preserve_absence_null_and_wide_values() {
        let optional = Maybe::<Item>::json_body_contract().unwrap();
        assert!((optional.field)(None, "item").is_ok_and(|value| value.is_none()));
        assert!((optional.field)(raw("null"), "item").is_ok_and(|value| value.is_none()));
        let value = format!(r#"{{"name":"wide","count":{}}}"#, u128::MAX);
        let parsed = (optional.field)(raw(&value), "item").ok().unwrap().unwrap();
        assert_eq!(parsed.0.count, u128::MAX);
        let required = Payload::<Item>::json_body_contract().unwrap();
        let missing = (required.field)(None, "item").err().unwrap();
        assert_eq!(
            missing.validation.errors[0].loc,
            crate::error::loc::body_field("item")
        );
        assert!(matches!(missing.extractor, JsonExtractError::Validation(_)));
    }

    #[test]
    fn validated_field_rejections_retain_the_layer_that_failed() {
        let contract = Checked::<Item>::json_body_contract().unwrap();
        let malformed = (contract.field)(raw(r#"{"name":7,"count":1}"#), "item")
            .err()
            .unwrap();
        assert!(matches!(
            malformed.extractor,
            ValidExtractError::Extract(JsonExtractError::Validation(_))
        ));
        let invalid = (contract.field)(raw(r#"{"name":"x","count":1}"#), "item")
            .err()
            .unwrap();
        assert!(matches!(
            invalid.extractor,
            ValidExtractError::Validation(_)
        ));
        let mut expected = crate::error::loc::body_field("item");
        expected.push(crate::error::LocItem::field("name"));
        assert_eq!(invalid.validation.errors[0].loc, expected);
        let read = (contract.read_error)(JsonExtractError::Cancelled);
        assert!(matches!(
            read,
            ValidExtractError::Extract(JsonExtractError::Cancelled)
        ));
    }

    #[test]
    fn aliases_wrappers_and_explicit_models_share_one_typed_plan() {
        type OptionalModel = Option<Item>;
        let payload = Parameter::<Payload<Item>, Payload<Item>>::extractor();
        let optional = Parameter::<Maybe<Item>, Maybe<Item>>::extractor();
        let validated = Parameter::<Checked<Item>, Checked<Item>>::extractor();
        let explicit: Parameter<Payload<Item>, Payload<Item>> =
            (&&&PhantomData::<Payload<Item>>).body_parameter();
        let model: Parameter<OptionalModel, Option<Json<Item>>> =
            (&&&PhantomData::<OptionalModel>).body_parameter();
        let plan = JsonBodyPlan::new(&[
            payload.info(Some("item"), false),
            optional.info(Some("note"), false),
            validated.info(Some("checked"), false),
        ]);
        assert!(plan.embedded && plan.required);
        assert!(!JsonBodyPlan::new(&[payload.info(None, false)]).embedded);
        assert!(JsonBodyPlan::new(&[explicit.info(Some("item"), true)]).embedded);
        let optional = JsonBodyPlan::new(&[
            optional.info(Some("first"), false),
            model.info(Some("second"), false),
        ]);
        assert!(optional.embedded && !optional.required);
    }
}
