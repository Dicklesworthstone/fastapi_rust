//! Request extraction traits and extractors.
//!
//! This module provides the [`FromRequest`] trait and common extractors
//! like [`Json`] and [`Path`] for parsing request data.

use crate::context::RequestContext;
use crate::error::{HttpError, ValidationError, ValidationErrors};
use crate::multipart;
use crate::request::{Body, Request, RequestBodyStream, RequestBodyStreamError};
use crate::response::IntoResponse;
pub use crate::response::ResponseContext;
use serde::de::{
    self, DeserializeOwned, Deserializer, IntoDeserializer, MapAccess, SeqAccess, Visitor,
};
use std::fmt;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::task::{Context, Poll};

#[doc(hidden)]
#[path = "json_body.rs"]
pub mod json_body;

#[path = "json_diagnostics.rs"]
mod json_diagnostics;

fn extractor_config<T: Send + Sync + 'static>(req: &Request) -> Option<&T> {
    req.get_extension::<T>()
        .or_else(|| req.get_extension::<AppState>()?.get::<T>())
}

/// Keep request cancellation distinct from malformed or failed body I/O so
/// optional extractors and custom exception handlers cannot mistake it for
/// absent input or a client validation error.
#[derive(Debug)]
pub(crate) enum BodyReadError {
    Stream(RequestBodyStreamError),
    Cancelled,
    DeadlineExceeded,
}

pub(crate) fn body_read_checkpoint(ctx: &RequestContext) -> Result<(), BodyReadError> {
    if ctx.deadline_exceeded() {
        return Err(BodyReadError::DeadlineExceeded);
    }
    ctx.checkpoint().map_err(|_| {
        if ctx.budget().is_past_deadline(ctx.cx().now()) {
            BodyReadError::DeadlineExceeded
        } else {
            BodyReadError::Cancelled
        }
    })
}

/// Poll with a cancellation wake source and periodically return control even
/// when the body produces immediately-ready chunks. Byte limits alone cannot
/// bound work on empty chunks, and awaiting a ready stream does not yield.
pub(crate) async fn next_body_chunk(
    ctx: &RequestContext,
    stream: &mut RequestBodyStream,
    chunks_since_yield: &mut u8,
) -> Result<Option<Vec<u8>>, BodyReadError> {
    body_read_checkpoint(ctx)?;
    if *chunks_since_yield == 32 {
        *chunks_since_yield = 0;
        asupersync::runtime::yield_now().await;
        body_read_checkpoint(ctx)?;
    }

    let mut cancelled = std::pin::pin!(ctx.cx().cancelled());
    let next = std::future::poll_fn(|task| {
        if let Err(error) = body_read_checkpoint(ctx) {
            return Poll::Ready(Err(error));
        }
        let next = stream.as_mut().poll_next(task);
        if next.is_pending() {
            // Register only while waiting for input. This observer owns its
            // registration and removes it when this read completes or drops.
            // Recheck after registration to close the cancellation race.
            let _ = cancelled.as_mut().poll(task);
        }
        if let Err(error) = body_read_checkpoint(ctx) {
            return Poll::Ready(Err(error));
        }
        next.map(|chunk| chunk.transpose().map_err(BodyReadError::Stream))
    })
    .await?;
    if next.is_some() {
        *chunks_since_yield += 1;
    }
    Ok(next)
}

async fn collect_body_limited(
    ctx: &RequestContext,
    body: Body,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    body_read_checkpoint(ctx)?;
    match body {
        Body::Empty => Ok(Vec::new()),
        Body::Bytes(b) => {
            if b.len() > limit {
                Err(BodyReadError::Stream(RequestBodyStreamError::TooLarge {
                    received: b.len(),
                    max: limit,
                }))
            } else {
                Ok(b)
            }
        }
        Body::Stream {
            stream,
            content_length,
        } => {
            let mut stream = stream.into_inner().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = content_length
                && n > limit
            {
                return Err(BodyReadError::Stream(RequestBodyStreamError::TooLarge {
                    received: n,
                    max: limit,
                }));
            }

            // Poll the stream without requiring Unpin.
            let mut out = Vec::with_capacity(content_length.unwrap_or(0).min(limit));
            let mut seen = 0usize;
            let mut chunks_since_yield = 0;
            while let Some(chunk) =
                next_body_chunk(ctx, &mut stream, &mut chunks_since_yield).await?
            {
                seen = seen.saturating_add(chunk.len());
                if seen > limit {
                    return Err(BodyReadError::Stream(RequestBodyStreamError::TooLarge {
                        received: seen,
                        max: limit,
                    }));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(out)
        }
    }
}

fn unfinished_buffered_body() -> BodyReadError {
    BodyReadError::Stream(RequestBodyStreamError::Io(
        "request body was consumed by an unfinished buffered read".to_owned(),
    ))
}

/// JSON and URL-encoded form readers share the original bytes, not decoded
/// values. Each reader keeps its own type, media policy and size limit. Store a
/// buffer only after EOF and a final checkpoint; a failed or dropped read must
/// never make a later optional extractor report absent input.
async fn shared_body_limited<'a>(
    ctx: &RequestContext,
    req: &'a mut Request,
    limit: usize,
) -> Result<&'a [u8], BodyReadError> {
    body_read_checkpoint(ctx)?;
    if req
        .buffered_body()
        .map_err(|()| unfinished_buffered_body())?
        .is_none()
    {
        let declared_length = match req.body() {
            // Zero is also used as an untrusted empty hint by custom streams.
            // Read their actual input; a positive declared size must match EOF.
            Body::Stream { content_length, .. } => content_length.filter(|length| *length > 0),
            Body::Empty | Body::Bytes(_) => None,
        };
        let bytes = collect_body_limited(ctx, req.begin_buffering_body(), limit).await?;
        body_read_checkpoint(ctx)?;
        if declared_length.is_some_and(|length| bytes.len() < length) {
            return Err(BodyReadError::Stream(
                RequestBodyStreamError::ConnectionClosed,
            ));
        }
        if declared_length.is_some_and(|length| bytes.len() > length) {
            return Err(BodyReadError::Stream(
                RequestBodyStreamError::InvalidFraming(
                    "request body exceeded its declared length".to_owned(),
                ),
            ));
        }
        req.complete_buffering_body(bytes);
    }
    body_read_checkpoint(ctx)?;
    let bytes = req
        .buffered_body()
        .map_err(|()| unfinished_buffered_body())?
        .expect("a successful buffered read retains its bytes");
    if bytes.len() > limit {
        return Err(BodyReadError::Stream(RequestBodyStreamError::TooLarge {
            received: bytes.len(),
            max: limit,
        }));
    }
    Ok(bytes)
}

/// Put a probed chunk back before the remaining request stream. Optional
/// multipart extraction must preserve incremental parsing and spool-backed files.
struct PrefixedBodyStream {
    prefix: Option<Vec<u8>>,
    stream: RequestBodyStream,
}

impl asupersync::stream::Stream for PrefixedBodyStream {
    type Item = Result<Vec<u8>, RequestBodyStreamError>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        task: &mut Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(prefix) = this.prefix.take() {
            std::task::Poll::Ready(Some(Ok(prefix)))
        } else {
            this.stream.as_mut().poll_next(task)
        }
    }
}

/// Determine actual body presence without trusting a length hint or buffering
/// the entire stream. A transport failure or oversized prefix is never absence.
async fn optional_body_present(
    ctx: &RequestContext,
    req: &mut Request,
    limit: usize,
) -> Result<bool, BodyReadError> {
    body_read_checkpoint(ctx)?;
    if let Some(bytes) = req
        .buffered_body()
        .map_err(|()| unfinished_buffered_body())?
    {
        // Completed multipart input is handled by its extractor before this
        // streaming probe. Other retained input must not be silently consumed.
        return if bytes.is_empty() {
            Ok(false)
        } else {
            Err(unfinished_buffered_body())
        };
    }
    let body = req.begin_buffering_body();
    let present = probe_body_present(ctx, req, body, limit).await?;
    body_read_checkpoint(ctx)?;
    if !present {
        req.complete_buffering_body(Vec::new());
    }
    Ok(present)
}

async fn probe_body_present(
    ctx: &RequestContext,
    req: &mut Request,
    body: Body,
    limit: usize,
) -> Result<bool, BodyReadError> {
    body_read_checkpoint(ctx)?;
    match body {
        Body::Empty => Ok(false),
        Body::Bytes(bytes) => {
            if bytes.len() > limit {
                return Err(BodyReadError::Stream(RequestBodyStreamError::TooLarge {
                    received: bytes.len(),
                    max: limit,
                }));
            }
            let present = !bytes.is_empty();
            req.set_body(Body::Bytes(bytes));
            Ok(present)
        }
        Body::Stream {
            stream,
            content_length,
        } => {
            if let Some(length) = content_length
                && length > limit
            {
                return Err(BodyReadError::Stream(RequestBodyStreamError::TooLarge {
                    received: length,
                    max: limit,
                }));
            }
            let mut stream = stream
                .into_inner()
                .unwrap_or_else(|error| error.into_inner());
            let mut chunks_since_yield = 0;
            loop {
                let next = next_body_chunk(ctx, &mut stream, &mut chunks_since_yield).await?;
                let Some(chunk) = next else {
                    return if content_length.is_some_and(|length| length > 0) {
                        Err(BodyReadError::Stream(
                            RequestBodyStreamError::ConnectionClosed,
                        ))
                    } else {
                        Ok(false)
                    };
                };
                if chunk.len() > limit {
                    return Err(BodyReadError::Stream(RequestBodyStreamError::TooLarge {
                        received: chunk.len(),
                        max: limit,
                    }));
                }
                if chunk.is_empty() {
                    continue;
                }
                let prefixed = PrefixedBodyStream {
                    prefix: Some(chunk),
                    stream,
                };
                req.set_body(match content_length {
                    Some(length) => Body::streaming_with_size(prefixed, length),
                    None => Body::streaming(prefixed),
                });
                return Ok(true);
            }
        }
    }
}

async fn parse_multipart_limited(
    ctx: &RequestContext,
    body: Body,
    limit: usize,
    parser: &multipart::MultipartParser,
) -> Result<(Vec<multipart::Part>, usize, multipart::MultipartHeaderStats), MultipartExtractError> {
    body_read_checkpoint(ctx).map_err(MultipartExtractError::from)?;
    match body {
        Body::Empty => parser
            .parse_with_header_stats(&[])
            .map(|(parts, headers)| (parts, 0, headers))
            .map_err(MultipartExtractError::from),
        Body::Bytes(bytes) => {
            if bytes.len() > limit {
                return Err(MultipartExtractError::PayloadTooLarge {
                    size: bytes.len(),
                    limit,
                });
            }
            parser
                .parse_with_header_stats(&bytes)
                .map(|(parts, headers)| (parts, bytes.len(), headers))
                .map_err(MultipartExtractError::from)
        }
        Body::Stream {
            stream,
            content_length,
        } => {
            let mut stream = stream.into_inner().unwrap_or_else(|e| e.into_inner());

            if let Some(n) = content_length
                && n > limit
            {
                return Err(MultipartExtractError::PayloadTooLarge { size: n, limit });
            }

            let mut state = multipart::MultipartStreamState::default();
            let mut buffer = Vec::new();
            let mut parts = Vec::new();
            let mut seen = 0usize;
            let mut chunks_since_yield = 0;

            while let Some(chunk) = next_body_chunk(ctx, &mut stream, &mut chunks_since_yield)
                .await
                .map_err(MultipartExtractError::from)?
            {
                seen = seen.saturating_add(chunk.len());
                if seen > limit {
                    return Err(MultipartExtractError::PayloadTooLarge { size: seen, limit });
                }

                buffer.extend_from_slice(&chunk);
                let mut newly_parsed = parser
                    .parse_incremental(&mut buffer, &mut state, false)
                    .map_err(MultipartExtractError::from)?;
                parts.append(&mut newly_parsed);
            }

            if content_length.is_some_and(|length| length > 0 && length != seen) {
                return Err(MultipartExtractError::BadRequest {
                    message: "Multipart body size differs from its declared content length".into(),
                });
            }

            let mut tail = parser
                .parse_incremental(&mut buffer, &mut state, true)
                .map_err(MultipartExtractError::from)?;
            parts.append(&mut tail);

            if !state.is_done() {
                return Err(MultipartExtractError::BadRequest {
                    message: RequestBodyStreamError::ConnectionClosed.to_string(),
                });
            }

            Ok((parts, seen, state.header_stats()))
        }
    }
}

#[cfg(test)]
mod body_read_tests {
    use super::*;
    use crate::{Method, StatusCode};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    const READY_PREFIX_LEN: usize = 1024;
    const FORM_TYPE: &str = "application/x-www-form-urlencoded";
    const MULTIPART_TYPE: &str = "multipart/form-data; boundary=b";
    const MULTIPART_BODY: &[u8] =
        b"--b\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\n42\r\n--b--\r\n";

    #[derive(Debug, serde::Deserialize)]
    struct Input {
        value: u32,
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn context() -> RequestContext {
        RequestContext::new(asupersync::Cx::for_testing(), 1)
    }

    fn request(content_type: &str, body: Body) -> Request {
        let mut request = Request::new(Method::Post, "/body-control");
        request
            .headers_mut()
            .insert("content-type", content_type.as_bytes().to_vec());
        request.set_body(body);
        request
    }

    fn ready_request(
        content_type: &str,
        prefix: &[u8],
        body: &[u8],
    ) -> (Request, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let prefix = prefix.to_vec();
        let chunks = (0..READY_PREFIX_LEN)
            .map(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(prefix.clone())
            })
            .chain([Ok(body.to_vec())]);
        (
            request(
                content_type,
                Body::streaming(asupersync::stream::iter(chunks)),
            ),
            reads,
        )
    }

    fn assert_cooperative<F: Future>(future: F, reads: &AtomicUsize) -> F::Output {
        let mut future = std::pin::pin!(future);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        assert!(future.as_mut().poll(&mut task).is_pending());
        assert!((1..READY_PREFIX_LEN).contains(&reads.load(Ordering::SeqCst)));
        assert!(wakes.0.load(Ordering::SeqCst) > 0);
        let result = futures_executor::block_on(future);
        assert_eq!(reads.load(Ordering::SeqCst), READY_PREFIX_LEN);
        result
    }

    #[test]
    fn body_readers_yield_on_ready_empty_chunks_and_preserve_valid_payloads() {
        let ctx = context();
        let (mut json, reads) = ready_request("application/json", b"", br#"{"value":42}"#);
        let value =
            assert_cooperative(Json::<Input>::from_request(&ctx, &mut json), &reads).unwrap();
        assert_eq!(value.value, 42);

        let (mut form, reads) = ready_request(FORM_TYPE, b"", b"value=42");
        let value =
            assert_cooperative(Form::<Input>::from_request(&ctx, &mut form), &reads).unwrap();
        assert_eq!(value.value, 42);

        let (mut named, reads) = ready_request("application/json", b"", br#"{"value":42}"#);
        let mut fields =
            assert_cooperative(JsonBodyFields::from_request(&ctx, &mut named, true), &reads)
                .unwrap();
        assert_eq!(fields.take::<Json<u32>>("value").unwrap().0, 42);

        let (mut multipart, reads) = ready_request(MULTIPART_TYPE, b"", MULTIPART_BODY);
        let value = assert_cooperative(
            multipart::MultipartForm::from_request(&ctx, &mut multipart),
            &reads,
        )
        .unwrap();
        assert_eq!(value.get_field("value"), Some("42"));

        let (mut optional, reads) = ready_request(MULTIPART_TYPE, b"", MULTIPART_BODY);
        let value = assert_cooperative(
            Option::<multipart::MultipartForm>::from_request(&ctx, &mut optional),
            &reads,
        )
        .unwrap()
        .unwrap();
        assert_eq!(value.get_field("value"), Some("42"));
    }

    #[test]
    fn body_readers_yield_on_nonempty_ready_chunks_without_changing_limits_or_errors() {
        let ctx = context();
        let (mut json, reads) = ready_request("application/json", b" ", br#"{"value":42}"#);
        let value =
            assert_cooperative(Json::<Input>::from_request(&ctx, &mut json), &reads).unwrap();
        assert_eq!(value.value, 42);

        // The error arrives after a cooperative yield, still with the same
        // configured size and typed/default response as a contiguous body.
        let ctx = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 2, 3);
        let (mut json, reads) = ready_request("application/json", b"", b"1234");
        let error =
            assert_cooperative(Json::<u32>::from_request(&ctx, &mut json), &reads).unwrap_err();
        assert!(matches!(
            error,
            JsonExtractError::PayloadTooLarge { size: 4, limit: 3 }
        ));
        assert_eq!(
            error.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        let (mut form, reads) = ready_request(FORM_TYPE, b"", b"value=42");
        let error =
            assert_cooperative(Form::<Input>::from_request(&ctx, &mut form), &reads).unwrap_err();
        assert!(matches!(
            error.kind,
            FormExtractErrorKind::PayloadTooLarge { size: 8, limit: 3 }
        ));
        assert_eq!(
            error.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        let ctx = context();
        let (mut malformed, reads) = ready_request("application/json", b"", b"{");
        let error = assert_cooperative(Json::<Input>::from_request(&ctx, &mut malformed), &reads)
            .unwrap_err();
        assert!(matches!(error, JsonExtractError::DeserializeError { .. }));
        assert_eq!(
            error.into_response().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    struct PendingBody {
        polls: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl asupersync::stream::Stream for PendingBody {
        type Item = Result<Vec<u8>, RequestBodyStreamError>;

        fn poll_next(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        }
    }

    impl Drop for PendingBody {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn assert_pending_cancellation<T: FromRequest>(
        content_type: &str,
        is_cancelled: impl Fn(&T::Error) -> bool,
    ) {
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let body = PendingBody {
            polls: Arc::clone(&polls),
            dropped: Arc::clone(&dropped),
        };
        let mut request = request(content_type, Body::streaming(body));
        let ctx = context();
        let mut extraction = Box::pin(T::from_request(&ctx, &mut request));
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        assert!(extraction.as_mut().poll(&mut task).is_pending());
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 0);

        ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
        assert!(
            wakes.0.load(Ordering::SeqCst) > 0,
            "cancellation must wake parked body reads"
        );
        let Poll::Ready(Err(error)) = extraction.as_mut().poll(&mut task) else {
            panic!("cancelled body extraction must stop with a typed error");
        };
        assert!(is_cancelled(&error));
        assert_eq!(
            error.into_response().status(),
            StatusCode::CLIENT_CLOSED_REQUEST
        );
        assert_eq!(
            polls.load(Ordering::SeqCst),
            1,
            "no body reads after cancellation"
        );
        drop(extraction);
        assert!(dropped.load(Ordering::SeqCst));
        assert!(matches!(request.body(), Body::Empty));
    }

    #[test]
    fn body_readers_wake_pending_input_on_cancellation_and_release_the_stream() {
        assert_pending_cancellation::<Json<Input>>("application/json", |error| {
            matches!(error, JsonExtractError::Cancelled)
        });
        assert_pending_cancellation::<Option<Json<Input>>>("application/json", |error| {
            matches!(error, JsonExtractError::Cancelled)
        });
        assert_pending_cancellation::<Form<Input>>(FORM_TYPE, |error| {
            matches!(error.kind, FormExtractErrorKind::Cancelled)
        });
        assert_pending_cancellation::<Option<Form<Input>>>(FORM_TYPE, |error| {
            matches!(error.kind, FormExtractErrorKind::Cancelled)
        });
        assert_pending_cancellation::<multipart::MultipartForm>(MULTIPART_TYPE, |error| {
            matches!(error, MultipartExtractError::Cancelled)
        });
        assert_pending_cancellation::<Option<multipart::MultipartForm>>(MULTIPART_TYPE, |error| {
            matches!(error, MultipartExtractError::Cancelled)
        });
    }

    #[test]
    fn body_readers_stop_after_yield_and_before_accepting_a_cancelled_ready_chunk() {
        let ctx = context();
        let (mut request, reads) = ready_request("application/json", b"", br#"{"value":42}"#);
        let mut extraction = Box::pin(JsonBodyFields::from_request(&ctx, &mut request, true));
        let mut task = Context::from_waker(Waker::noop());
        assert!(extraction.as_mut().poll(&mut task).is_pending());
        let before = reads.load(Ordering::SeqCst);
        assert!((1..READY_PREFIX_LEN).contains(&before));
        ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
        assert!(matches!(
            extraction.as_mut().poll(&mut task),
            Poll::Ready(Err(JsonExtractError::Cancelled))
        ));
        assert_eq!(reads.load(Ordering::SeqCst), before);

        let ctx = context();
        let cancel = ctx.cx().clone();
        let chunks = [Ok(br#"{"value":42}"#.to_vec())]
            .into_iter()
            .inspect(move |_| {
                cancel.cancel_fast(asupersync::types::CancelKind::User);
            });
        let mut request = self::request(
            "application/json",
            Body::streaming(asupersync::stream::iter(chunks)),
        );
        assert!(matches!(
            futures_executor::block_on(Json::<Input>::from_request(&ctx, &mut request)),
            Err(JsonExtractError::Cancelled)
        ));
    }

    #[test]
    fn body_reader_drop_unregisters_its_cancellation_observer() {
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let body = PendingBody {
            polls,
            dropped: Arc::clone(&dropped),
        };
        let mut request = request("application/json", Body::streaming(body));
        let ctx = context();
        let mut extraction = Box::pin(Json::<Input>::from_request(&ctx, &mut request));
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task = Context::from_waker(&waker);
        assert!(extraction.as_mut().poll(&mut task).is_pending());
        drop(extraction);
        assert!(dropped.load(Ordering::SeqCst));
        ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
        assert_eq!(
            wakes.0.load(Ordering::SeqCst),
            0,
            "dropped reads must not retain wake registrations"
        );
    }

    #[test]
    fn body_readers_reject_expired_deadlines_and_exhausted_budgets_before_reading() {
        let contexts = [
            context().with_deadline(asupersync::Time::ZERO),
            RequestContext::new(
                asupersync::Cx::for_testing_with_budget(
                    asupersync::Budget::INFINITE.with_deadline(asupersync::Time::ZERO),
                ),
                2,
            ),
        ];
        for ctx in contexts {
            let (mut json, reads) = ready_request("application/json", b"", br#"{"value":42}"#);
            let error =
                futures_executor::block_on(Option::<Json<Input>>::from_request(&ctx, &mut json))
                    .unwrap_err();
            assert!(matches!(error, JsonExtractError::DeadlineExceeded));
            assert_eq!(error.into_response().status(), StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(reads.load(Ordering::SeqCst), 0);

            let mut form = request(FORM_TYPE, Body::Bytes(b"value=42".to_vec()));
            let error =
                futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut form))
                    .unwrap_err();
            assert!(matches!(error.kind, FormExtractErrorKind::DeadlineExceeded));
            assert_eq!(error.into_response().status(), StatusCode::GATEWAY_TIMEOUT);

            let mut multipart = request(MULTIPART_TYPE, Body::Bytes(MULTIPART_BODY.to_vec()));
            let error = futures_executor::block_on(
                Option::<multipart::MultipartForm>::from_request(&ctx, &mut multipart),
            )
            .unwrap_err();
            assert!(matches!(error, MultipartExtractError::DeadlineExceeded));
            assert_eq!(error.into_response().status(), StatusCode::GATEWAY_TIMEOUT);
        }

        for budget in [
            asupersync::Budget::INFINITE.with_poll_quota(0),
            asupersync::Budget::INFINITE.with_cost_quota(0),
        ] {
            let ctx = RequestContext::new(asupersync::Cx::for_testing_with_budget(budget), 3);
            let (mut request, reads) = ready_request("application/json", b"", br#"{"value":42}"#);
            assert!(matches!(
                futures_executor::block_on(Json::<Input>::from_request(&ctx, &mut request)),
                Err(JsonExtractError::Cancelled)
            ));
            assert_eq!(reads.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn shared_json_keeps_original_numbers_for_each_model_and_named_field() {
        #[derive(Debug, serde::Deserialize)]
        struct WideInput {
            value: u128,
        }

        let ctx = context();
        let body = format!(r#"{{"value":{}}}"#, u128::MAX);
        let (mut request, reads) = ready_request("application/json", b"", body.as_bytes());
        let first = futures_executor::block_on(Json::<WideInput>::from_request(&ctx, &mut request))
            .unwrap();
        assert_eq!(first.value, u128::MAX);
        let second =
            futures_executor::block_on(Option::<Json<WideInput>>::from_request(&ctx, &mut request))
                .unwrap()
                .unwrap();
        assert_eq!(second.value, u128::MAX);
        let mut fields =
            futures_executor::block_on(JsonBodyFields::from_request(&ctx, &mut request, true))
                .unwrap();
        assert_eq!(fields.take::<Json<u128>>("value").unwrap().0, u128::MAX);
        assert_eq!(reads.load(Ordering::SeqCst), READY_PREFIX_LEN);
        assert!(matches!(request.body(), Body::Empty));
        let debug = format!("{request:?}");
        assert!(debug.contains("Complete { len:"));
        assert!(!debug.contains(&format!("{:?}", body.as_bytes())));
    }

    #[test]
    fn shared_form_keeps_repeated_fields_for_models_and_named_parameters() {
        #[derive(Debug, serde::Deserialize)]
        struct RepeatedInput {
            value: Vec<u32>,
        }

        let ctx = context();
        let (mut request, reads) = ready_request(FORM_TYPE, b"", b"value=1&value=2");
        let first =
            futures_executor::block_on(Form::<Input>::from_request(&ctx, &mut request)).unwrap();
        assert_eq!(first.value, 2);
        let second = futures_executor::block_on(Option::<Form<RepeatedInput>>::from_request(
            &ctx,
            &mut request,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(second.value, [1, 2]);
        let mut fields =
            futures_executor::block_on(NamedFormFields::read(&ctx, &mut request)).unwrap();
        assert_eq!(fields.required::<Vec<u32>>("value").unwrap(), [1, 2]);
        assert_eq!(reads.load(Ordering::SeqCst), READY_PREFIX_LEN);

        let restricted = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 2, 4);
        let error = futures_executor::block_on(Option::<Form<Input>>::from_request(
            &restricted,
            &mut request,
        ))
        .unwrap_err();
        assert!(matches!(
            error.kind,
            FormExtractErrorKind::PayloadTooLarge { size: 15, limit: 4 }
        ));
        request
            .headers_mut()
            .insert("content-type", b"text/plain".to_vec());
        let error = futures_executor::block_on(Form::<Input>::from_request(&ctx, &mut request))
            .unwrap_err();
        assert!(matches!(
            error.kind,
            FormExtractErrorKind::WrongContentType { .. }
        ));
    }

    #[test]
    fn shared_json_rechecks_policy_and_explicit_body_changes_invalidate_it() {
        let ctx = context();
        let mut request = request("application/json", Body::Bytes(b"42".to_vec()));
        assert_eq!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut request))
                .unwrap()
                .0,
            42
        );

        request.insert_extension(JsonConfig::new().limit(1));
        assert!(matches!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut request)),
            Err(JsonExtractError::PayloadTooLarge { size: 2, limit: 1 })
        ));
        request.insert_extension(JsonConfig::new().content_type("application/vnd.test+json"));
        assert!(matches!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut request)),
            Err(JsonExtractError::UnsupportedMediaType { .. })
        ));
        request.insert_extension(JsonConfig::new());

        request.restrict_body_limit(1);
        let restricted = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 2, 1);
        assert!(matches!(
            futures_executor::block_on(Json::<u32>::from_request(&restricted, &mut request)),
            Err(JsonExtractError::PayloadTooLarge { size: 2, limit: 1 })
        ));
        assert_eq!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut request))
                .unwrap()
                .0,
            42
        );

        request.set_body(Body::Bytes(b"7".to_vec()));
        assert_eq!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut request))
                .unwrap()
                .0,
            7
        );
        assert!(matches!(request.take_body(), Body::Empty));
        assert!(
            futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut request),)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn shared_body_rechecks_cancellation_and_deadlines_before_reuse() {
        let ctx = context();
        let mut json = request("application/json", Body::Bytes(b"42".to_vec()));
        futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut json)).unwrap();
        let mut form = request(FORM_TYPE, Body::Bytes(b"value=42".to_vec()));
        futures_executor::block_on(Form::<Input>::from_request(&ctx, &mut form)).unwrap();

        let expired = context().with_deadline(asupersync::Time::ZERO);
        assert!(matches!(
            futures_executor::block_on(Option::<Json<u32>>::from_request(&expired, &mut json),),
            Err(JsonExtractError::DeadlineExceeded)
        ));
        let error =
            futures_executor::block_on(Option::<Form<Input>>::from_request(&expired, &mut form))
                .unwrap_err();
        assert!(matches!(error.kind, FormExtractErrorKind::DeadlineExceeded));

        ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
        assert!(matches!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut json),),
            Err(JsonExtractError::Cancelled)
        ));
        let error =
            futures_executor::block_on(Form::<Input>::from_request(&ctx, &mut form)).unwrap_err();
        assert!(matches!(error.kind, FormExtractErrorKind::Cancelled));
    }

    #[test]
    fn shared_body_does_not_turn_incomplete_reads_into_optional_absence() {
        let ctx = context();
        for length in [1, 3] {
            let body =
                Body::streaming_with_size(asupersync::stream::iter([Ok(b"42".to_vec())]), length);
            let mut json = request("application/json", body);
            assert!(matches!(
                futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut json),),
                Err(JsonExtractError::ReadError { .. })
            ));
            assert!(matches!(
                futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut json),),
                Err(JsonExtractError::ReadError { .. })
            ));
        }

        let chunks = [
            Ok(b"value=42".to_vec()),
            Err(RequestBodyStreamError::ConnectionClosed),
        ];
        let mut form = request(FORM_TYPE, Body::streaming(asupersync::stream::iter(chunks)));
        let error =
            futures_executor::block_on(Form::<Input>::from_request(&ctx, &mut form)).unwrap_err();
        assert!(matches!(error.kind, FormExtractErrorKind::ReadError(_)));
        let error =
            futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut form))
                .unwrap_err();
        assert!(matches!(error.kind, FormExtractErrorKind::ReadError(_)));

        let dropped = Arc::new(AtomicBool::new(false));
        let body = PendingBody {
            polls: Arc::new(AtomicUsize::new(0)),
            dropped: Arc::clone(&dropped),
        };
        let mut json = request("application/json", Body::streaming(body));
        let mut extraction = Box::pin(Json::<u32>::from_request(&ctx, &mut json));
        let mut task = Context::from_waker(Waker::noop());
        assert!(extraction.as_mut().poll(&mut task).is_pending());
        drop(extraction);
        assert!(dropped.load(Ordering::SeqCst));
        assert!(matches!(
            futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut json),),
            Err(JsonExtractError::ReadError { .. })
        ));
        json.set_body(Body::Bytes(b"7".to_vec()));
        assert_eq!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut json))
                .unwrap()
                .0,
            7
        );
    }

    #[test]
    fn shared_json_reparses_each_type_and_preserves_optional_null() {
        let ctx = context();
        let mut request = request("application/json", Body::Bytes(br#""hello""#.to_vec()));
        assert!(matches!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut request),),
            Err(JsonExtractError::Validation(_))
        ));
        assert_eq!(
            futures_executor::block_on(Json::<String>::from_request(&ctx, &mut request))
                .unwrap()
                .0,
            "hello"
        );
        request.set_body(Body::Bytes(b"null".to_vec()));
        for _ in 0..2 {
            assert!(
                futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut request),)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(matches!(
            futures_executor::block_on(Json::<u32>::from_request(&ctx, &mut request),),
            Err(JsonExtractError::Validation(_))
        ));
    }

    #[test]
    fn optional_form_rechecks_cancellation_after_dropping_an_eof_stream() {
        struct CancelOnDrop(asupersync::Cx);

        impl asupersync::stream::Stream for CancelOnDrop {
            type Item = Result<Vec<u8>, RequestBodyStreamError>;

            fn poll_next(
                self: Pin<&mut Self>,
                _task: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                Poll::Ready(None)
            }
        }

        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel_fast(asupersync::types::CancelKind::User);
            }
        }

        let ctx = context();
        let mut request = request(FORM_TYPE, Body::streaming(CancelOnDrop(ctx.cx().clone())));
        let error =
            futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut request))
                .unwrap_err();
        assert!(matches!(error.kind, FormExtractErrorKind::Cancelled));

        // The failed read must not leave cached absence for a healthy context.
        let error = futures_executor::block_on(Option::<Form<Input>>::from_request(
            &context(),
            &mut request,
        ))
        .unwrap_err();
        assert!(matches!(error.kind, FormExtractErrorKind::ReadError(_)));
    }

    #[test]
    fn optional_form_probe_failures_and_drops_remain_errors_on_reuse() {
        let ctx = context();
        let mut failed = request(
            FORM_TYPE,
            Body::streaming(asupersync::stream::iter([Err(
                RequestBodyStreamError::ConnectionClosed,
            )])),
        );
        for _ in 0..2 {
            let error =
                futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut failed))
                    .unwrap_err();
            assert!(matches!(error.kind, FormExtractErrorKind::ReadError(_)));
        }

        let restricted = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 2, 4);
        let mut oversized = request(FORM_TYPE, Body::Bytes(b"value=42".to_vec()));
        let error = futures_executor::block_on(Option::<Form<Input>>::from_request(
            &restricted,
            &mut oversized,
        ))
        .unwrap_err();
        assert!(matches!(
            error.kind,
            FormExtractErrorKind::PayloadTooLarge { .. }
        ));
        let error =
            futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut oversized))
                .unwrap_err();
        assert!(matches!(error.kind, FormExtractErrorKind::ReadError(_)));

        for cancel in [false, true] {
            let ctx = context();
            let dropped = Arc::new(AtomicBool::new(false));
            let body = PendingBody {
                polls: Arc::new(AtomicUsize::new(0)),
                dropped: Arc::clone(&dropped),
            };
            let mut request = request(FORM_TYPE, Body::streaming(body));
            let mut extraction = Box::pin(Option::<Form<Input>>::from_request(&ctx, &mut request));
            let mut task = Context::from_waker(Waker::noop());
            assert!(extraction.as_mut().poll(&mut task).is_pending());
            if cancel {
                ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
                let Poll::Ready(Err(error)) = extraction.as_mut().poll(&mut task) else {
                    panic!("cancelled optional form extraction must stop");
                };
                assert!(matches!(error.kind, FormExtractErrorKind::Cancelled));
            }
            drop(extraction);
            assert!(dropped.load(Ordering::SeqCst));
            let error = futures_executor::block_on(Option::<Form<Input>>::from_request(
                &context(),
                &mut request,
            ))
            .unwrap_err();
            assert!(matches!(error.kind, FormExtractErrorKind::ReadError(_)));
        }
    }
}

/// Trait for types that can be extracted from a request.
///
/// This is the core abstraction for request handlers. Each parameter
/// in a handler function implements this trait.
///
/// The `ctx` parameter provides access to the request context, including
/// asupersync's capability context for cancellation checkpoints and
/// budget-aware operations.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::{FromRequest, Request, RequestContext};
///
/// struct MyExtractor(String);
///
/// impl FromRequest for MyExtractor {
///     type Error = std::convert::Infallible;
///
///     async fn from_request(
///         ctx: &RequestContext,
///         req: &mut Request,
///     ) -> Result<Self, Self::Error> {
///         // Check for cancellation before expensive work
///         let _ = ctx.checkpoint();
///         Ok(MyExtractor("extracted".to_string()))
///     }
/// }
/// ```
pub trait FromRequest: Sized {
    /// Error type when extraction fails.
    type Error: IntoResponse;

    /// Whether extraction can return the framework's standard 422 validation
    /// response. Optional extraction preserves validation failures.
    const HAS_VALIDATION_RESPONSE: bool = false;

    /// Static body encoding, used to reject incompatible shared body inputs.
    #[doc(hidden)]
    fn body_media_type() -> Option<&'static str> {
        None
    }

    /// Typed JSON participation, independent of aliases and imported names.
    #[doc(hidden)]
    fn json_body_contract() -> Option<json_body::JsonBodyContract<Self>> {
        None
    }

    /// Whether an extraction error means that the requested input is absent.
    ///
    /// The default is false: wrapping a custom extractor in [`Option`] must not
    /// silently discard its errors. Override this only for typed missing-input
    /// errors, never malformed values, failed validation, or transport failures.
    /// Extractors for a whole body or grouped parameters should override
    /// [`Self::from_request_optional`] to distinguish an absent source from
    /// missing required fields inside a supplied value.
    fn is_missing(_error: &Self::Error) -> bool {
        false
    }

    /// Extract an optional value while retaining the original rejection type.
    ///
    /// Returns `None` only for genuine absence. Custom extractors can override
    /// this hook when absence must be determined before parsing their input.
    fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> impl Future<Output = Result<Option<Self>, Self::Error>> + Send {
        extract_optional::<Self>(ctx, req)
    }

    /// Register request parameters reached through a dependency graph.
    fn register_dependency_inputs(entry: crate::RouteEntry) -> crate::RouteEntry {
        entry
    }

    /// Describe authentication performed by this extractor for OpenAPI.
    ///
    /// OpenAPI generation calls this for extractors with static metadata. It does not extract credentials
    /// or authorize requests. Ordinary extractors have no security metadata.
    fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
        None
    }

    /// Describe authentication using the final application state at OpenAPI generation.
    /// Request-local configuration affects extraction for that request only.
    fn security_metadata_with_state(
        _state: &crate::app::StateContainer,
    ) -> Option<fastapi_openapi::SecurityMetadata> {
        Self::security_metadata()
    }

    /// Location of values checked by [`Valid`].
    ///
    /// Model validators use body-relative locations. Extractors override this
    /// prefix to report validation failures against their actual request source,
    /// while retaining nested field names and array indices. This is evaluated
    /// only on validation failure, never on the successful extraction path.
    fn validation_location() -> Vec<crate::error::LocItem> {
        crate::error::loc::body()
    }

    /// Extract a value from the request.
    ///
    /// # Parameters
    ///
    /// - `ctx`: The request context providing access to asupersync capabilities
    /// - `req`: The HTTP request to extract from
    fn from_request(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> impl Future<Output = Result<Self, Self::Error>> + Send;
}

pub(crate) async fn extract_optional<T: FromRequest>(
    ctx: &RequestContext,
    req: &mut Request,
) -> Result<Option<T>, T::Error> {
    match T::from_request(ctx, req).await {
        Ok(value) => Ok(Some(value)),
        Err(error) if T::is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Authorization represents one credential, not a comma-separated list. Read
/// the original fields so HTTP/1's last-value view and HTTP/2's combined view
/// cannot select different identities from the same ambiguous request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DuplicateAuthorization;

pub(crate) fn authorization_header(req: &Request) -> Result<Option<&[u8]>, DuplicateAuthorization> {
    let mut fields = req.headers().get_all("authorization");
    let first = fields.next();
    if fields.next().is_some() {
        return Err(DuplicateAuthorization);
    }
    Ok(first)
}

/// Content-Type is a singleton field. Validate the original occurrences before
/// choosing a body parser so HTTP/1 and HTTP/2 cannot disagree about its meaning.
#[derive(Debug)]
pub(crate) enum ContentTypeError {
    Duplicate,
    Malformed(fastapi_types::MediaTypeError),
}

impl fmt::Display for ContentTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => f.write_str("Multiple Content-Type header fields are not allowed"),
            Self::Malformed(error) => write!(f, "Invalid Content-Type: {error}"),
        }
    }
}

pub(crate) fn content_type_header(
    req: &Request,
) -> Result<Option<fastapi_types::MediaType<'_>>, ContentTypeError> {
    let mut fields = req.headers().get_all("content-type");
    let first = fields.next();
    if fields.next().is_some() {
        return Err(ContentTypeError::Duplicate);
    }
    first
        .map(fastapi_types::MediaType::parse)
        .transpose()
        .map_err(ContentTypeError::Malformed)
}

#[derive(Debug, Clone, Copy)]
enum TokenCredentialError {
    InvalidScheme,
    Empty,
    InvalidFormat,
}

/// Basic and Bearer use token68 credentials (RFC 9110 section 11.2 and
/// RFC 6750 section 2.1). Consume the complete field rather than silently
/// authenticating the first word of a malformed or combined credential.
fn token_credential<'a>(
    header: &'a str,
    expected_scheme: &str,
) -> Result<&'a str, TokenCredentialError> {
    let header = header.trim_matches([' ', '\t']);
    let (scheme, token) = header.split_once(' ').unwrap_or((header, ""));
    if !scheme.eq_ignore_ascii_case(expected_scheme) {
        return Err(TokenCredentialError::InvalidScheme);
    }
    let token = token.trim_start_matches(' ');
    if token.is_empty() {
        return Err(TokenCredentialError::Empty);
    }
    let unpadded = token.trim_end_matches('=');
    if unpadded.is_empty()
        || !unpadded.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'+' | b'/')
        })
    {
        return Err(TokenCredentialError::InvalidFormat);
    }
    Ok(token)
}

/// Authorization is shared by several credential extractors. A different valid
/// scheme means this credential was not supplied; malformed input for the
/// selected scheme or multiple fields still reaches its typed rejection.
pub(crate) fn has_other_authorization_scheme(req: &Request, expected: &str) -> bool {
    let Some(scheme) = authorization_header(req)
        .ok()
        .flatten()
        .and_then(|header| std::str::from_utf8(header).ok())
        .and_then(|header| header.split_ascii_whitespace().next())
    else {
        return false;
    };
    scheme.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
    }) && !scheme.eq_ignore_ascii_case(expected)
}

// ============================================================================
// Multipart Form Extractor
// ============================================================================

/// Error when multipart extraction fails.
#[derive(Debug, Clone)]
pub enum MultipartExtractError {
    /// Wrong or missing content type.
    UnsupportedMediaType { actual: Option<String> },
    /// Missing/invalid boundary or invalid multipart format.
    BadRequest { message: String },
    /// Payload too large.
    PayloadTooLarge { size: usize, limit: usize },
    /// Body stream read error.
    ReadError { message: String },
    /// Request cancellation or an exhausted runtime budget stopped body extraction.
    Cancelled,
    /// The request or runtime deadline elapsed before the body was complete.
    DeadlineExceeded,
}

impl fmt::Display for MultipartExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedMediaType { actual } => {
                if let Some(ct) = actual {
                    write!(f, "Expected Content-Type: multipart/form-data, got: {ct}")
                } else {
                    write!(
                        f,
                        "Missing Content-Type header, expected multipart/form-data"
                    )
                }
            }
            Self::BadRequest { message } => write!(f, "{message}"),
            Self::PayloadTooLarge { size, limit } => write!(
                f,
                "Request body too large: {size} bytes exceeds {limit} byte limit"
            ),
            Self::ReadError { message } => write!(f, "Failed to read request body: {message}"),
            Self::Cancelled => write!(f, "request cancelled"),
            Self::DeadlineExceeded => write!(f, "request body deadline exceeded"),
        }
    }
}

impl std::error::Error for MultipartExtractError {}

impl From<multipart::MultipartError> for MultipartExtractError {
    fn from(error: multipart::MultipartError) -> Self {
        match error {
            multipart::MultipartError::FileTooLarge { size, max }
            | multipart::MultipartError::TotalTooLarge { size, max }
            | multipart::MultipartError::PartHeadersTooLarge { size, max } => {
                Self::PayloadTooLarge { size, limit: max }
            }
            multipart::MultipartError::Io { detail } => Self::ReadError { message: detail },
            other => Self::BadRequest {
                message: other.to_string(),
            },
        }
    }
}

impl From<BodyReadError> for MultipartExtractError {
    fn from(error: BodyReadError) -> Self {
        match error {
            BodyReadError::Stream(RequestBodyStreamError::TooLarge { received, max }) => {
                Self::PayloadTooLarge {
                    size: received,
                    limit: max,
                }
            }
            BodyReadError::Stream(RequestBodyStreamError::ConnectionClosed) => Self::BadRequest {
                message: RequestBodyStreamError::ConnectionClosed.to_string(),
            },
            BodyReadError::Stream(RequestBodyStreamError::InvalidFraming(message)) => {
                Self::BadRequest { message }
            }
            BodyReadError::Stream(RequestBodyStreamError::Io(message)) => {
                Self::ReadError { message }
            }
            BodyReadError::Cancelled => Self::Cancelled,
            BodyReadError::DeadlineExceeded => Self::DeadlineExceeded,
        }
    }
}

impl IntoResponse for MultipartExtractError {
    fn into_response(self) -> crate::response::Response {
        use crate::response::{Response, ResponseBody, StatusCode};

        let (status, detail) = match self {
            Self::UnsupportedMediaType { actual: _ } => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, self.to_string())
            }
            Self::BadRequest { message } => (StatusCode::BAD_REQUEST, message),
            Self::PayloadTooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, self.to_string()),
            Self::ReadError { .. } => (StatusCode::BAD_REQUEST, self.to_string()),
            Self::Cancelled => (StatusCode::CLIENT_CLOSED_REQUEST, self.to_string()),
            Self::DeadlineExceeded => (StatusCode::GATEWAY_TIMEOUT, self.to_string()),
        };

        let body = serde_json::json!({ "detail": detail });
        Response::with_status(status)
            .header("content-type", b"application/json".to_vec())
            .body(ResponseBody::Bytes(body.to_string().into_bytes()))
    }
}

impl IntoResponse for multipart::FileFieldError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        let error = match self {
            Self::Missing(name) => ValidationError::missing(crate::error::loc::body_field(&name)),
            Self::ExpectedFile { name, index } => {
                let mut loc = crate::error::loc::body_field(&name);
                if let Some(index) = index {
                    loc.push(crate::error::LocItem::index(index));
                }
                ValidationError::type_error(loc, "uploaded file")
            }
            Self::Storage => return Err(self),
        };
        Ok(ValidationErrors::single(error))
    }

    fn into_response(self) -> crate::Response {
        match self.into_validation_errors() {
            Ok(errors) => errors.into_response(),
            Err(_) => HttpError::internal().into_response(),
        }
    }
}

/// A function dependency can return this error to propagate both multipart
/// parsing failures and field validation without losing the original response.
#[derive(Debug)]
pub enum MultipartInputError {
    /// Reading or decoding the multipart body failed.
    Body(MultipartExtractError),
    /// A named file could not be selected or read.
    File(multipart::FileFieldError),
    /// A text field or form model could not be decoded or validated.
    Form(ValidExtractError<FormExtractError>),
}

impl From<MultipartExtractError> for MultipartInputError {
    fn from(error: MultipartExtractError) -> Self {
        Self::Body(error)
    }
}

impl From<multipart::FileFieldError> for MultipartInputError {
    fn from(error: multipart::FileFieldError) -> Self {
        Self::File(error)
    }
}

impl From<FormExtractError> for MultipartInputError {
    fn from(error: FormExtractError) -> Self {
        Self::Form(ValidExtractError::Extract(error))
    }
}

impl From<ValidExtractError<FormExtractError>> for MultipartInputError {
    fn from(error: ValidExtractError<FormExtractError>) -> Self {
        Self::Form(error)
    }
}

impl IntoResponse for MultipartInputError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        match self {
            Self::Body(_) => Err(self),
            Self::File(error) => error.into_validation_errors().map_err(Self::File),
            Self::Form(error) => error.into_validation_errors().map_err(Self::Form),
        }
    }

    fn into_response(self) -> crate::Response {
        match self {
            Self::Body(error) => error.into_response(),
            Self::File(error) => error.into_response(),
            Self::Form(error) => error.into_response(),
        }
    }
}

fn multipart_boundary(req: &Request) -> Result<String, MultipartExtractError> {
    let mut fields = req.headers().get_all("content-type");
    let first = fields.next();
    if fields.next().is_some() {
        return Err(MultipartExtractError::BadRequest {
            message: "Multiple Content-Type headers are not allowed for multipart bodies".into(),
        });
    }
    let Some(first) = first else {
        return Err(MultipartExtractError::UnsupportedMediaType { actual: None });
    };
    let content_type =
        std::str::from_utf8(first).map_err(|_| MultipartExtractError::BadRequest {
            message: "Invalid UTF-8 in multipart Content-Type".into(),
        })?;
    let main = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim_matches([' ', '\t']);
    if !main.eq_ignore_ascii_case("multipart/form-data") {
        return Err(MultipartExtractError::UnsupportedMediaType {
            actual: Some(content_type.to_owned()),
        });
    }
    multipart::parse_boundary(content_type).map_err(MultipartExtractError::from)
}

impl FromRequest for multipart::MultipartStream {
    type Error = MultipartExtractError;

    fn body_media_type() -> Option<&'static str> {
        Some("multipart/form-data")
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        body_read_checkpoint(ctx).map_err(MultipartExtractError::from)?;
        // An ambiguous Content-Type is not hidden by an empty optional body.
        if req.headers().get_all("content-type").nth(1).is_some() {
            multipart_boundary(req)?;
        }
        let limit = extractor_config::<multipart::MultipartConfig>(req)
            .map_or(
                multipart::DEFAULT_MAX_TOTAL_SIZE,
                multipart::MultipartConfig::get_max_total_size,
            )
            .min(ctx.max_body_size());
        if !optional_body_present(ctx, req, limit)
            .await
            .map_err(MultipartExtractError::from)?
        {
            return Ok(None);
        }
        Self::from_request(ctx, req).await.map(Some)
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        body_read_checkpoint(ctx).map_err(MultipartExtractError::from)?;
        let boundary = multipart_boundary(req)?;
        let config = extractor_config::<multipart::MultipartConfig>(req)
            .cloned()
            .unwrap_or_default();
        if req
            .buffered_body()
            .map_err(|()| MultipartExtractError::from(unfinished_buffered_body()))?
            .is_some_and(|bytes| !bytes.is_empty())
        {
            return Err(unfinished_buffered_body().into());
        }
        // Progressive consumers own the source. Mark it consumed so a later
        // optional parser cannot mistake an unfinished stream for absent input.
        Self::from_body(ctx.clone(), req.begin_buffering_body(), &boundary, config)
    }
}

impl FromRequest for multipart::MultipartForm {
    type Error = MultipartExtractError;

    fn body_media_type() -> Option<&'static str> {
        Some("multipart/form-data")
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        body_read_checkpoint(ctx).map_err(MultipartExtractError::from)?;
        if req.headers().get_all("content-type").nth(1).is_some() {
            multipart_boundary(req)?;
        }
        if req
            .buffered_multipart()
            .map_err(|()| MultipartExtractError::from(unfinished_buffered_body()))?
            .is_some()
        {
            return Self::from_request(ctx, req).await.map(Some);
        }
        let limit = extractor_config::<multipart::MultipartConfig>(req)
            .map_or(
                multipart::DEFAULT_MAX_TOTAL_SIZE,
                multipart::MultipartConfig::get_max_total_size,
            )
            .min(ctx.max_body_size());
        let present = optional_body_present(ctx, req, limit)
            .await
            .map_err(MultipartExtractError::from)?;
        if !present {
            return Ok(None);
        }
        Self::from_request(ctx, req).await.map(Some)
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        body_read_checkpoint(ctx).map_err(MultipartExtractError::from)?;
        let boundary = multipart_boundary(req)?;

        let multipart_config = extractor_config::<multipart::MultipartConfig>(req)
            .cloned()
            .unwrap_or_default();
        let limit = multipart_config
            .get_max_total_size()
            .min(ctx.max_body_size());
        if req
            .buffered_multipart()
            .map_err(|()| MultipartExtractError::from(unfinished_buffered_body()))?
            .is_none()
        {
            let parser = multipart::MultipartParser::new(&boundary, multipart_config.clone());
            let (parts, wire_size, header_stats) =
                parse_multipart_limited(ctx, req.begin_buffering_body(), limit, &parser).await?;
            // Includes cancellation triggered by dropping a completed source.
            body_read_checkpoint(ctx).map_err(MultipartExtractError::from)?;
            req.complete_buffering_multipart(multipart::CachedMultipart::new(
                boundary.clone(),
                parts,
                wire_size,
                header_stats,
            ));
        }
        body_read_checkpoint(ctx).map_err(MultipartExtractError::from)?;
        req.buffered_multipart()
            .map_err(|()| MultipartExtractError::from(unfinished_buffered_body()))?
            .expect("a successful multipart read retains its parsed input")
            .replay(&boundary, &multipart_config, ctx.max_body_size())
            .map_err(MultipartExtractError::from)
    }
}

#[cfg(test)]
mod multipart_extractor_tests {
    use super::*;
    use crate::request::Method;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    #[test]
    fn multipart_extract_success() {
        let ctx = test_context();
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"field1\"\r\n",
            "\r\n",
            "value1\r\n",
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "Hello\r\n",
            "------boundary--\r\n"
        );

        let mut req = Request::new(Method::Post, "/upload");
        req.headers_mut().insert(
            "content-type",
            format!("multipart/form-data; boundary={boundary}").into_bytes(),
        );
        req.set_body(Body::Bytes(body.as_bytes().to_vec()));

        let form =
            futures_executor::block_on(multipart::MultipartForm::from_request(&ctx, &mut req))
                .expect("multipart parse");
        assert_eq!(form.get_field("field1"), Some("value1"));
        let file = form.get_file("file").expect("file");
        assert_eq!(file.filename, "test.txt");
        assert_eq!(file.content_type, "text/plain");
        assert_eq!(file.bytes().expect("read upload bytes"), b"Hello".to_vec());
    }

    #[test]
    fn multipart_extract_wrong_content_type() {
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/upload");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{}".to_vec()));

        let err =
            futures_executor::block_on(multipart::MultipartForm::from_request(&ctx, &mut req))
                .unwrap_err();
        assert!(matches!(
            err,
            MultipartExtractError::UnsupportedMediaType { actual: Some(_) }
        ));
    }

    #[test]
    fn multipart_extract_missing_boundary_is_bad_request() {
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/upload");
        req.headers_mut()
            .insert("content-type", b"multipart/form-data".to_vec());
        req.set_body(Body::Bytes(b"".to_vec()));

        let err =
            futures_executor::block_on(multipart::MultipartForm::from_request(&ctx, &mut req))
                .unwrap_err();
        assert!(matches!(err, MultipartExtractError::BadRequest { .. }));
    }

    #[test]
    fn multipart_extract_streaming_body() {
        use asupersync::stream;

        let ctx = test_context();
        let boundary = "----boundary";
        let body = concat!(
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"field1\"\r\n",
            "\r\n",
            "value1\r\n",
            "------boundary\r\n",
            "Content-Disposition: form-data; name=\"file\"; filename=\"test.txt\"\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "Hello stream\r\n",
            "------boundary--\r\n"
        )
        .as_bytes()
        .to_vec();

        let chunks: Vec<Result<Vec<u8>, RequestBodyStreamError>> =
            body.chunks(7).map(|chunk| Ok(chunk.to_vec())).collect();
        let stream = stream::iter(chunks);

        let mut req = Request::new(Method::Post, "/upload");
        req.headers_mut().insert(
            "content-type",
            format!("multipart/form-data; boundary={boundary}").into_bytes(),
        );
        req.set_body(Body::streaming(stream));

        let form =
            futures_executor::block_on(multipart::MultipartForm::from_request(&ctx, &mut req))
                .expect("multipart parse");
        assert_eq!(form.get_field("field1"), Some("value1"));
        let file = form.get_file("file").expect("file");
        assert_eq!(
            file.bytes().expect("read upload bytes"),
            b"Hello stream".to_vec()
        );
    }

    #[test]
    fn multipart_stream_limit_counts_boundaries_and_headers() {
        let body = b"--b\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\nv\r\n--b--\r\n";
        let ctx = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 1, body.len() - 1);
        let mut req = Request::new(Method::Post, "/upload");
        req.headers_mut()
            .insert("content-type", b"multipart/form-data; boundary=b".to_vec());
        req.insert_extension(multipart::MultipartConfig::new().max_total_size(body.len() * 2));
        let chunks: Vec<Result<Vec<u8>, RequestBodyStreamError>> =
            body.chunks(8).map(|chunk| Ok(chunk.to_vec())).collect();
        req.set_body(Body::streaming(asupersync::stream::iter(chunks)));
        let result =
            futures_executor::block_on(multipart::MultipartForm::from_request(&ctx, &mut req));
        assert!(
            matches!(result, Err(MultipartExtractError::PayloadTooLarge { size, limit })
            if size == body.len() && limit == body.len() - 1)
        );
    }

    #[test]
    fn multipart_extract_file_too_large_maps_to_payload_too_large() {
        let ctx = RequestContext::with_body_limit(
            asupersync::Cx::for_testing(),
            1,
            multipart::DEFAULT_MAX_TOTAL_SIZE,
        );
        let boundary = "----boundary";
        let oversized = vec![b'a'; multipart::DEFAULT_MAX_FILE_SIZE + 1];

        let mut body = Vec::new();
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"big.bin\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
        body.extend_from_slice(&oversized);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let mut req = Request::new(Method::Post, "/upload");
        req.headers_mut().insert(
            "content-type",
            format!("multipart/form-data; boundary={boundary}").into_bytes(),
        );
        req.set_body(Body::Bytes(body));

        let err =
            futures_executor::block_on(multipart::MultipartForm::from_request(&ctx, &mut req))
                .unwrap_err();
        assert!(matches!(err, MultipartExtractError::PayloadTooLarge { .. }));
        if let MultipartExtractError::PayloadTooLarge { size, limit } = err {
            assert!(size > limit);
            assert_eq!(limit, multipart::DEFAULT_MAX_FILE_SIZE);
        }
    }
}

#[cfg(test)]
mod multipart_reuse_tests {
    use super::*;
    use crate::multipart::{MultipartConfig, MultipartForm};
    use crate::{Method, StatusCode};
    use futures_executor::block_on;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FILE_HEADERS: &str = concat!(
        "Content-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n",
        "Content-Type: application/octet-stream\r\n",
        "X-Tag: first\r\n",
        "X-Tag: \tsecond \t\r\n\r\n",
    );
    const BODY: &str = concat!(
        "--b\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\npolicy\r\n",
        "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.bin\"\r\n",
        "Content-Type: application/octet-stream\r\n",
        "X-Tag: first\r\nX-Tag: \tsecond \t\r\n\r\noriginal\r\n--b--\r\n",
    );

    fn context() -> RequestContext {
        RequestContext::new(asupersync::Cx::for_testing(), 1)
    }

    fn request(body: Body) -> Request {
        let mut req = Request::new(Method::Post, "/multipart-reuse");
        req.headers_mut()
            .insert("content-type", b"multipart/form-data; boundary=b".to_vec());
        req.set_body(body);
        req
    }

    #[test]
    fn shared_multipart_spools_are_read_once_and_mutable_uploads_are_isolated() {
        let ctx = context();
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let chunks = BODY.as_bytes().chunks(17).map(move |chunk| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(chunk.to_vec())
        });
        let mut req = request(Body::streaming(asupersync::stream::iter(chunks)));
        req.insert_extension(MultipartConfig::new().spool_threshold(1));
        let mut first = block_on(MultipartForm::from_request(&ctx, &mut req)).unwrap();
        let second = block_on(MultipartForm::from_request(&ctx, &mut req)).unwrap();
        let third = block_on(Option::<MultipartForm>::from_request(&ctx, &mut req))
            .unwrap()
            .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), BODY.len().div_ceil(17));
        assert!(std::ptr::eq(first.parts(), second.parts()));
        assert!(std::ptr::eq(second.parts(), third.parts()));
        let spool = first.parts()[1].spooled_path().unwrap().to_path_buf();
        let mut upload = first.take_file("file").unwrap();
        assert_ne!(upload.spooled_path(), Some(spool.as_path()));
        block_on(upload.write(b"modified")).unwrap();
        assert_eq!(upload.bytes().unwrap(), b"modified");
        block_on(upload.close()).unwrap();
        assert_eq!(
            second.get_file("file").unwrap().bytes().unwrap(),
            b"original"
        );
        assert_eq!(third.get_field("title"), Some("policy"));
        drop((first, second, third));
        assert!(spool.exists(), "the request still owns the shared input");
        req.set_body(Body::Empty);
        assert!(
            !spool.exists(),
            "replacing input releases its last spool owner"
        );
    }

    #[test]
    fn shared_multipart_rechecks_wire_file_field_and_original_header_limits() {
        let ctx = context();
        let mut req = request(Body::Bytes(BODY.as_bytes().to_vec()));
        block_on(MultipartForm::from_request(&ctx, &mut req)).unwrap();
        for (config, status) in [
            (
                MultipartConfig::new().max_total_size(BODY.len() - 1),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                MultipartConfig::new().max_file_size(7),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                MultipartConfig::new().max_fields(1),
                StatusCode::BAD_REQUEST,
            ),
            (
                MultipartConfig::new().max_part_headers(3),
                StatusCode::BAD_REQUEST,
            ),
            (
                MultipartConfig::new().max_part_headers_size(FILE_HEADERS.len() - 1),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
        ] {
            req.insert_extension(config);
            let error =
                block_on(Option::<MultipartForm>::from_request(&ctx, &mut req)).unwrap_err();
            assert_eq!(error.into_response().status(), status);
        }
        req.insert_extension(
            MultipartConfig::new()
                .max_total_size(BODY.len())
                .max_file_size(8)
                .max_fields(2)
                .max_part_headers(4)
                .max_part_headers_size(FILE_HEADERS.len()),
        );
        assert_eq!(
            block_on(MultipartForm::from_request(&ctx, &mut req))
                .unwrap()
                .len(),
            2
        );
        let strict =
            RequestContext::with_body_limit(asupersync::Cx::for_testing(), 2, BODY.len() - 1);
        assert!(matches!(
            block_on(MultipartForm::from_request(&strict, &mut req)),
            Err(MultipartExtractError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn shared_multipart_rechecks_media_boundary_and_cancellation() {
        let ctx = context();
        let mut req = request(Body::Bytes(BODY.as_bytes().to_vec()));
        block_on(MultipartForm::from_request(&ctx, &mut req)).unwrap();
        req.headers_mut().insert(
            "content-type",
            b"multipart/form-data; boundary=different".to_vec(),
        );
        assert!(matches!(
            block_on(Option::<MultipartForm>::from_request(&ctx, &mut req)),
            Err(MultipartExtractError::BadRequest { .. })
        ));
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        assert!(matches!(
            block_on(MultipartForm::from_request(&ctx, &mut req)),
            Err(MultipartExtractError::UnsupportedMediaType { .. })
        ));
        req.headers_mut()
            .insert("content-type", b"multipart/form-data; boundary=b".to_vec());
        ctx.cx().cancel_fast(asupersync::types::CancelKind::User);
        assert!(matches!(
            block_on(MultipartForm::from_request(&ctx, &mut req)),
            Err(MultipartExtractError::Cancelled)
        ));
    }

    #[test]
    fn shared_multipart_replacement_and_explicit_consumption_discard_old_input() {
        let ctx = context();
        let mut req = request(Body::Bytes(BODY.as_bytes().to_vec()));
        let mut original = block_on(MultipartForm::from_request(&ctx, &mut req)).unwrap();
        let mut changed = original.clone();
        block_on(changed.take_file("file").unwrap().write(b"modified")).unwrap();
        assert_eq!(
            original.take_file("file").unwrap().bytes().unwrap(),
            b"original"
        );
        req.set_body(Body::Bytes(
            BODY.replace("original", "updated").into_bytes(),
        ));
        let replaced = block_on(MultipartForm::from_request(&ctx, &mut req)).unwrap();
        assert_eq!(
            replaced.get_file("file").unwrap().bytes().unwrap(),
            b"updated"
        );
        assert!(matches!(req.take_body(), Body::Empty));
        assert!(
            block_on(Option::<MultipartForm>::from_request(&ctx, &mut req))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn multipart_eof_must_match_positive_declared_length_before_publication() {
        for declared in [BODY.len() - 1, BODY.len() + 1] {
            let ctx = context();
            let input = asupersync::stream::iter([Ok(BODY.as_bytes().to_vec())]);
            let mut req = request(Body::streaming_with_size(input, declared));
            assert!(matches!(
                block_on(MultipartForm::from_request(&ctx, &mut req)),
                Err(MultipartExtractError::BadRequest { .. })
            ));
            assert!(matches!(
                block_on(Option::<MultipartForm>::from_request(&ctx, &mut req)),
                Err(MultipartExtractError::BadRequest { .. })
            ));
        }
        for declared in [0, BODY.len()] {
            let input = asupersync::stream::iter([Ok(BODY.as_bytes().to_vec())]);
            let mut req = request(Body::streaming_with_size(input, declared));
            assert_eq!(
                block_on(MultipartForm::from_request(&context(), &mut req))
                    .unwrap()
                    .len(),
                2
            );
        }
    }

    struct PendingInput;

    impl asupersync::stream::Stream for PendingInput {
        type Item = Result<Vec<u8>, RequestBodyStreamError>;

        fn poll_next(self: Pin<&mut Self>, _task: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    #[test]
    fn failed_or_abandoned_multipart_reads_do_not_become_optional_absence() {
        let ctx = context();
        let input = asupersync::stream::iter([
            Ok(BODY.as_bytes().to_vec()),
            Err(RequestBodyStreamError::ConnectionClosed),
        ]);
        let mut req = request(Body::streaming(input));
        assert!(block_on(MultipartForm::from_request(&ctx, &mut req)).is_err());
        assert!(block_on(Option::<MultipartForm>::from_request(&ctx, &mut req)).is_err());

        req.set_body(Body::streaming(PendingInput));
        let mut future = Box::pin(Option::<MultipartForm>::from_request(&ctx, &mut req));
        let mut task = Context::from_waker(std::task::Waker::noop());
        assert!(future.as_mut().poll(&mut task).is_pending());
        drop(future);
        assert!(block_on(Option::<MultipartForm>::from_request(&ctx, &mut req)).is_err());

        req.set_body(Body::Bytes(BODY.as_bytes().to_vec()));
        let stream = block_on(multipart::MultipartStream::from_request(&ctx, &mut req)).unwrap();
        drop(stream);
        assert!(block_on(Option::<MultipartForm>::from_request(&ctx, &mut req)).is_err());
    }

    struct CancelOnDrop {
        cx: asupersync::Cx,
        chunk: Option<Vec<u8>>,
    }

    impl asupersync::stream::Stream for CancelOnDrop {
        type Item = Result<Vec<u8>, RequestBodyStreamError>;

        fn poll_next(
            mut self: Pin<&mut Self>,
            _task: &mut Context<'_>,
        ) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.chunk.take().map(Ok))
        }
    }

    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.cx.cancel_fast(asupersync::types::CancelKind::User);
        }
    }

    #[test]
    fn multipart_source_drop_cancellation_prevents_cached_success_or_absence() {
        for chunk in [None, Some(BODY.as_bytes().to_vec())] {
            let ctx = context();
            let mut req = request(Body::streaming(CancelOnDrop {
                cx: ctx.cx().clone(),
                chunk,
            }));
            assert!(matches!(
                block_on(Option::<MultipartForm>::from_request(&ctx, &mut req)),
                Err(MultipartExtractError::Cancelled)
            ));
            assert!(block_on(Option::<MultipartForm>::from_request(&context(), &mut req)).is_err());
        }
    }

    #[test]
    fn empty_multipart_document_remains_present_across_optional_readers() {
        let ctx = context();
        let mut req = request(Body::Bytes(b"--b--\r\n".to_vec()));
        for _ in 0..2 {
            let parsed = block_on(Option::<MultipartForm>::from_request(&ctx, &mut req))
                .unwrap()
                .unwrap();
            assert!(parsed.is_empty());
        }
        req.set_body(Body::Empty);
        for _ in 0..2 {
            assert!(
                block_on(Option::<MultipartForm>::from_request(&ctx, &mut req))
                    .unwrap()
                    .is_none()
            );
        }
    }
}

// Implement for Option to make extractors optional
impl<T: FromRequest> FromRequest for Option<T> {
    type Error = T::Error;
    const HAS_VALIDATION_RESPONSE: bool = T::HAS_VALIDATION_RESPONSE;

    fn body_media_type() -> Option<&'static str> {
        T::body_media_type()
    }

    fn json_body_contract() -> Option<json_body::JsonBodyContract<Self>> {
        T::json_body_contract().map(json_body::JsonBodyContract::optional)
    }

    fn register_dependency_inputs(entry: crate::RouteEntry) -> crate::RouteEntry {
        T::register_dependency_inputs(entry)
    }

    fn validation_location() -> Vec<crate::error::LocItem> {
        T::validation_location()
    }

    fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
        T::security_metadata().map(|mut metadata| {
            metadata.required = false;
            metadata
        })
    }

    fn security_metadata_with_state(
        state: &crate::app::StateContainer,
    ) -> Option<fastapi_openapi::SecurityMetadata> {
        T::security_metadata_with_state(state).map(|mut metadata| {
            metadata.required = false;
            metadata
        })
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        T::from_request_optional(ctx, req).await
    }
}

// Implement for RequestContext itself - allows handlers to receive the context
impl FromRequest for RequestContext {
    type Error = std::convert::Infallible;

    async fn from_request(ctx: &RequestContext, _req: &mut Request) -> Result<Self, Self::Error> {
        Ok(ctx.clone())
    }
}

/// Share the request's pending response metadata without consuming request data.
impl FromRequest for ResponseContext {
    type Error = std::convert::Infallible;

    async fn from_request(ctx: &RequestContext, _req: &mut Request) -> Result<Self, Self::Error> {
        Ok(ctx.response().clone())
    }
}

// ============================================================================
// JSON Body Extractor
// ============================================================================

/// Default maximum JSON body size (1MB).
pub const DEFAULT_JSON_LIMIT: usize = 1024 * 1024;

/// Configuration for JSON extraction.
///
/// Set the application default with `App::builder().state(JsonConfig::new().limit(bytes))`.
/// A `JsonConfig` inserted into the request's extensions takes precedence. The
/// request context's body size limit always bounds the number of bytes read.
#[derive(Debug, Clone)]
pub struct JsonConfig {
    /// Maximum body size in bytes.
    limit: usize,
    /// Content-Type header value to accept (case-insensitive).
    /// If None, accepts any application/json variant.
    content_type: Option<String>,
}

impl Default for JsonConfig {
    fn default() -> Self {
        Self {
            limit: DEFAULT_JSON_LIMIT,
            content_type: None,
        }
    }
}

impl JsonConfig {
    /// Create a new JSON configuration.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the maximum body size limit.
    #[must_use]
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    /// Accept only this media type. Matching ignores case and media type parameters.
    #[must_use]
    pub fn content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Returns the configured size limit.
    #[must_use]
    pub fn get_limit(&self) -> usize {
        self.limit
    }
}

/// JSON body extractor.
///
/// Extracts a JSON body from the request and deserializes it to type `T`.
///
/// # Error Responses
///
/// - **400 Bad Request**: Content-Type is malformed or repeated
/// - **415 Unsupported Media Type**: Content-Type is not `application/json`
/// - **413 Payload Too Large**: Body exceeds configured size limit
/// - **422 Unprocessable Entity**: JSON parsing failed
///
/// # Example
///
/// ```ignore
/// use fastapi_core::extract::Json;
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct CreateUser {
///     name: String,
///     email: String,
/// }
///
/// async fn create_user(Json(user): Json<CreateUser>) -> impl IntoResponse {
///     format!("Created user: {}", user.name)
/// }
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct Json<T>(pub T);

impl<T> Json<T> {
    /// Unwrap the inner value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for Json<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Json<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Error returned when JSON extraction fails.
#[derive(Debug, Clone)]
pub enum JsonExtractError {
    /// A JSON model or named field failed deserialization or model validation.
    Validation(Box<ValidationErrors>),
    /// The Content-Type field is malformed or appears more than once.
    InvalidContentType {
        /// Why the field cannot safely select a body parser.
        message: String,
    },
    /// Content-Type header is missing or not application/json.
    UnsupportedMediaType {
        /// The actual Content-Type received (if any).
        actual: Option<String>,
    },
    /// Request body exceeds the size limit.
    PayloadTooLarge {
        /// The actual body size.
        size: usize,
        /// The configured limit.
        limit: usize,
    },
    /// Failed to read the request body (stream error).
    ReadError {
        /// The body read error message.
        message: String,
    },
    /// Request cancellation or an exhausted runtime budget stopped body extraction.
    Cancelled,
    /// The request or runtime deadline elapsed before the body was complete.
    DeadlineExceeded,
    /// JSON deserialization failed.
    DeserializeError {
        /// The serde_json error message.
        message: String,
        /// Line number where error occurred (if available).
        line: Option<usize>,
        /// Column number where error occurred (if available).
        column: Option<usize>,
    },
}

impl std::fmt::Display for JsonExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Validation(errors) => std::fmt::Display::fmt(errors, f),
            Self::InvalidContentType { message } => f.write_str(message),
            Self::UnsupportedMediaType { actual } => {
                if let Some(ct) = actual {
                    write!(f, "Unsupported Content-Type for JSON body: {ct}")
                } else {
                    write!(f, "Missing Content-Type header for JSON body")
                }
            }
            Self::PayloadTooLarge { size, limit } => {
                write!(
                    f,
                    "Request body too large: {size} bytes exceeds {limit} byte limit"
                )
            }
            Self::ReadError { message } => write!(f, "Failed to read request body: {message}"),
            Self::Cancelled => write!(f, "request cancelled"),
            Self::DeadlineExceeded => write!(f, "request body deadline exceeded"),
            Self::DeserializeError {
                message,
                line,
                column,
            } => {
                if let (Some(l), Some(c)) = (line, column) {
                    write!(f, "JSON parse error at line {l}, column {c}: {message}")
                } else {
                    write!(f, "JSON parse error: {message}")
                }
            }
        }
    }
}

impl std::error::Error for JsonExtractError {}

impl JsonExtractError {
    fn from_parse_failure(failure: json_diagnostics::Failure) -> Self {
        if failure.error.is_data() {
            Self::Validation(Box::new(json_model_errors(
                failure,
                crate::error::loc::body(),
            )))
        } else {
            Self::DeserializeError {
                message: failure.error.to_string(),
                line: Some(failure.error.line()),
                column: Some(failure.error.column()),
            }
        }
    }

    fn deserialization_errors(
        message: String,
        line: Option<usize>,
        column: Option<usize>,
    ) -> ValidationErrors {
        let msg = if let (Some(l), Some(c)) = (line, column) {
            format!("JSON parse error at line {l}, column {c}: {message}")
        } else {
            format!("JSON parse error: {message}")
        };
        ValidationErrors::single(ValidationError::json_invalid(
            crate::error::loc::body(),
            msg,
        ))
    }
}

fn json_model_errors(
    failure: json_diagnostics::Failure,
    mut location: Vec<crate::error::LocItem>,
) -> ValidationErrors {
    let error_type = if failure.error.is_data() {
        location.extend(failure.path.into_iter().map(|segment| match segment {
            json_diagnostics::Segment::Field(field) => crate::error::LocItem::field(field),
            json_diagnostics::Segment::Index(index) => crate::error::LocItem::index(index),
        }));
        crate::error::error_types::JSON_TYPE
    } else {
        crate::error::error_types::JSON_INVALID
    };
    ValidationErrors::single(
        ValidationError::new(error_type, location).with_msg(failure.error.to_string()),
    )
}

impl From<BodyReadError> for JsonExtractError {
    fn from(error: BodyReadError) -> Self {
        match error {
            BodyReadError::Stream(RequestBodyStreamError::TooLarge { received, max }) => {
                Self::PayloadTooLarge {
                    size: received,
                    limit: max,
                }
            }
            BodyReadError::Stream(error) => Self::ReadError {
                message: error.to_string(),
            },
            BodyReadError::Cancelled => Self::Cancelled,
            BodyReadError::DeadlineExceeded => Self::DeadlineExceeded,
        }
    }
}

impl IntoResponse for JsonExtractError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        match self {
            Self::Validation(errors) => Ok(*errors),
            Self::DeserializeError {
                message,
                line,
                column,
            } => Ok(Self::deserialization_errors(message, line, column)),
            other => Err(other),
        }
    }

    fn into_response(self) -> crate::response::Response {
        match self {
            Self::Validation(errors) => (*errors).into_response(),
            Self::InvalidContentType { message } => HttpError::bad_request()
                .with_detail(message)
                .into_response(),
            Self::UnsupportedMediaType { .. } => HttpError::unsupported_media_type()
                .with_detail(self.to_string())
                .into_response(),
            Self::PayloadTooLarge { size, limit } => HttpError::payload_too_large()
                .with_detail(format!(
                    "Request body too large: {size} bytes exceeds {limit} byte limit"
                ))
                .into_response(),
            Self::ReadError { message } => HttpError::bad_request()
                .with_detail(format!("Failed to read request body: {message}"))
                .into_response(),
            Self::Cancelled => crate::context::CancelledError.into_response(),
            Self::DeadlineExceeded => HttpError::new(crate::response::StatusCode::GATEWAY_TIMEOUT)
                .with_detail("request body deadline exceeded")
                .into_response(),
            Self::DeserializeError {
                message,
                line,
                column,
            } => Self::deserialization_errors(message, line, column).into_response(),
        }
    }
}

impl<T: DeserializeOwned> FromRequest for Json<T> {
    type Error = JsonExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn body_media_type() -> Option<&'static str> {
        Some("application/json")
    }

    fn json_body_contract() -> Option<json_body::JsonBodyContract<Self>> {
        Some(json_body::JsonBodyContract {
            required: true,
            field: |value, name| {
                <Self as JsonBodyField>::from_json_field(value, name).map_err(|errors| {
                    json_body::JsonFieldError {
                        extractor: JsonExtractError::Validation(Box::new(errors.clone())),
                        validation: errors,
                    }
                })
            },
            read_error: |error| error,
        })
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        let bytes = read_json_body(ctx, req, true).await?;
        if bytes.is_empty() {
            return Ok(None);
        }
        json_diagnostics::from_slice::<Option<T>>(bytes)
            .map(|value| value.map(Json))
            .map_err(JsonExtractError::from_parse_failure)
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let bytes = read_json_body(ctx, req, false).await?;
        json_diagnostics::from_slice(bytes)
            .map(Json)
            .map_err(JsonExtractError::from_parse_failure)
    }
}

/// Share the content-type and body-limit policy between whole-model and named
/// JSON extraction. Only an optional, empty body may omit its content type.
async fn read_json_body<'a>(
    ctx: &RequestContext,
    req: &'a mut Request,
    allow_empty: bool,
) -> Result<&'a [u8], JsonExtractError> {
    body_read_checkpoint(ctx).map_err(JsonExtractError::from)?;
    let content_type =
        content_type_header(req).map_err(|error| JsonExtractError::InvalidContentType {
            message: error.to_string(),
        })?;
    let default_config = JsonConfig::default();
    let config = extractor_config::<JsonConfig>(req).unwrap_or(&default_config);
    let is_json = content_type.as_ref().is_some_and(|media_type| {
        if let Some(expected) = &config.content_type {
            return fastapi_types::MediaType::parse(expected.as_bytes())
                .is_ok_and(|expected| media_type.matches(expected.type_(), expected.subtype()));
        }
        media_type.is_json()
    });
    let mut content_type_error = (!is_json).then(|| JsonExtractError::UnsupportedMediaType {
        actual: req
            .headers()
            .get_all("content-type")
            .next()
            .map(|value| String::from_utf8_lossy(value).into_owned()),
    });
    if !allow_empty && let Some(error) = content_type_error.take() {
        return Err(error);
    }

    let limit = config.limit.min(ctx.max_body_size());
    let bytes = shared_body_limited(ctx, req, limit)
        .await
        .map_err(|error| match error {
            BodyReadError::Stream(RequestBodyStreamError::TooLarge { received, .. }) => {
                JsonExtractError::PayloadTooLarge {
                    size: received,
                    limit,
                }
            }
            other => JsonExtractError::from(other),
        })?;
    body_read_checkpoint(ctx).map_err(JsonExtractError::from)?;
    if !bytes.is_empty()
        && let Some(error) = content_type_error
    {
        return Err(error);
    }
    Ok(bytes)
}

/// One JSON object shared by the named body parameters of a macro route.
///
/// Keep raw field values until their turn in the extraction order. An intermediate
/// `serde_json::Value` would narrow wide integers and change custom deserialization
/// behavior. Each field is deserialized directly from its original JSON text.
#[doc(hidden)]
#[derive(Debug)]
pub struct JsonBodyFields(std::collections::HashMap<String, Box<serde_json::value::RawValue>>);

impl JsonBodyFields {
    /// Read a combined body once, allowing absence only when every field is optional.
    pub async fn from_request(
        ctx: &RequestContext,
        req: &mut Request,
        required: bool,
    ) -> Result<Self, JsonExtractError> {
        let bytes = read_json_body(ctx, req, !required).await?;
        if !required && bytes.is_empty() {
            return Ok(Self(std::collections::HashMap::new()));
        }
        json_diagnostics::from_slice(bytes)
            .map(Self)
            .map_err(JsonExtractError::from_parse_failure)
    }

    /// Consume a named field and preserve its location on failure.
    pub fn take<T: JsonBodyField>(&mut self, name: &str) -> Result<T, ValidationErrors> {
        T::from_json_field(self.0.remove(name), name)
    }
}

/// Typed conversion for one parameter in a combined JSON body.
#[doc(hidden)]
pub trait JsonBodyField: Sized {
    /// Convert the original JSON field, or report a missing required parameter.
    fn from_json_field(
        value: Option<Box<serde_json::value::RawValue>>,
        name: &str,
    ) -> Result<Self, ValidationErrors>;
}

impl<T: DeserializeOwned> JsonBodyField for Json<T> {
    fn from_json_field(
        value: Option<Box<serde_json::value::RawValue>>,
        name: &str,
    ) -> Result<Self, ValidationErrors> {
        let location = crate::error::loc::body_field(name);
        let value = value
            .ok_or_else(|| ValidationErrors::single(ValidationError::missing(location.clone())))?;
        json_diagnostics::from_slice(value.get().as_bytes())
            .map(Json)
            .map_err(|failure| json_model_errors(failure, location))
    }
}

impl<T: JsonBodyField> JsonBodyField for Option<T> {
    fn from_json_field(
        value: Option<Box<serde_json::value::RawValue>>,
        name: &str,
    ) -> Result<Self, ValidationErrors> {
        match value {
            None => Ok(None),
            Some(value) if value.get() == "null" => Ok(None),
            Some(value) => T::from_json_field(Some(value), name).map(Some),
        }
    }
}

impl<T> JsonBodyField for Valid<T>
where
    T: JsonBodyField + Deref,
    T::Target: Validate,
{
    fn from_json_field(
        value: Option<Box<serde_json::value::RawValue>>,
        name: &str,
    ) -> Result<Self, ValidationErrors> {
        let inner = T::from_json_field(value, name)?;
        inner.validate().map_err(|mut errors| {
            for error in &mut errors.errors {
                let mut location = crate::error::loc::body_field(name);
                let relative =
                    if error.loc.first().and_then(crate::error::LocItem::as_str) == Some("body") {
                        &error.loc[1..]
                    } else {
                        &error.loc[..]
                    };
                location.extend_from_slice(relative);
                error.loc = location;
            }
            *errors
        })?;
        Ok(Valid(inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::Method;

    // Helper to create a test context
    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    // Helper to create a request with JSON body
    fn json_request(body: &str) -> Request {
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(body.as_bytes().to_vec()));
        req
    }

    #[test]
    fn nested_json_diagnostics_are_shared_by_whole_optional_and_named_extractors() {
        #[derive(serde::Deserialize)]
        struct Item {
            #[serde(rename = "unit-price", alias = "price")]
            _price: u32,
        }
        #[derive(serde::Deserialize)]
        struct Payload {
            #[serde(rename = "line-items", alias = "items")]
            _items: Vec<Item>,
        }
        let context = test_context();
        let body = r#"{"items":[{"unit-price":1},{"price":"bad"}]}"#;
        let expected = vec![
            crate::error::LocItem::field("body"),
            crate::error::LocItem::field("items"),
            crate::error::LocItem::index(1),
            crate::error::LocItem::field("price"),
        ];
        for optional in [false, true] {
            let mut request = json_request(body);
            let error = if optional {
                futures_executor::block_on(Option::<Json<Payload>>::from_request(
                    &context,
                    &mut request,
                ))
                .err()
                .unwrap()
            } else {
                futures_executor::block_on(Json::<Payload>::from_request(&context, &mut request))
                    .err()
                    .unwrap()
            };
            assert!(matches!(error, JsonExtractError::Validation(_)));
            let errors = error.into_validation_errors().unwrap();
            assert_eq!(errors.errors.len(), 1);
            assert_eq!(errors.errors[0].error_type, "json_type");
            assert_eq!(errors.errors[0].loc, expected);
        }

        let mut request = json_request(&format!(r#"{{"payload":{body}}}"#));
        let mut fields =
            futures_executor::block_on(JsonBodyFields::from_request(&context, &mut request, true))
                .unwrap();
        let errors = fields
            .take::<Option<Json<Payload>>>("payload")
            .err()
            .unwrap();
        let mut named = expected;
        named.insert(1, crate::error::LocItem::field("payload"));
        assert_eq!(errors.errors[0].error_type, "json_type");
        assert_eq!(errors.errors[0].loc, named);
    }

    #[test]
    fn json_models_distinguish_valid_wrong_shape_from_syntax_and_trailing_input() {
        let context = test_context();
        for body in ["null", "[]", "42"] {
            let mut request = json_request(body);
            let error = futures_executor::block_on(JsonBodyFields::from_request(
                &context,
                &mut request,
                true,
            ))
            .unwrap_err();
            assert!(matches!(error, JsonExtractError::Validation(_)));
            let errors = error.into_validation_errors().unwrap();
            assert_eq!(errors.errors[0].error_type, "json_type");
            assert_eq!(errors.errors[0].loc, crate::error::loc::body());
        }
        for body in ["{", "{} null", r#"{"bad":}"#] {
            let mut request = json_request(body);
            let error = futures_executor::block_on(JsonBodyFields::from_request(
                &context,
                &mut request,
                true,
            ))
            .unwrap_err();
            assert!(matches!(error, JsonExtractError::DeserializeError { .. }));
            let errors = error.into_validation_errors().unwrap();
            assert_eq!(errors.errors[0].error_type, "json_invalid");
            assert_eq!(errors.errors[0].loc, crate::error::loc::body());
        }
    }

    #[test]
    fn named_json_body_reads_stream_once_for_all_fields() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let chunks_read = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&chunks_read);
        let chunks = [
            Ok(br#"{"title":"#.to_vec()),
            Ok(br#""shared","numbers":[1,"#.to_vec()),
            Ok(br#"2,3]}"#.to_vec()),
        ]
        .into_iter()
        .inspect(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let mut req = json_request("");
        req.set_body(Body::streaming(asupersync::stream::iter(chunks)));
        let mut fields = futures_executor::block_on(JsonBodyFields::from_request(
            &test_context(),
            &mut req,
            true,
        ))
        .unwrap();
        assert_eq!(fields.take::<Json<String>>("title").unwrap().0, "shared");
        assert_eq!(
            fields.take::<Json<Vec<u32>>>("numbers").unwrap().0,
            [1, 2, 3]
        );
        assert_eq!(chunks_read.load(Ordering::SeqCst), 3);
        assert!(matches!(req.body(), Body::Empty));
    }

    #[test]
    fn named_json_body_preserves_wide_integer_and_nested_wire_values() {
        #[derive(serde::Deserialize)]
        struct Wide {
            value: u128,
            minimum: i128,
        }

        let mut req = json_request(
            r#"{"unsigned":340282366920938463463374607431768211455,
                "signed":-170141183460469231731687303715884105728,
                "nested":{"value":18446744073709551616,
                          "minimum":-170141183460469231731687303715884105728}}"#,
        );
        let mut fields = futures_executor::block_on(JsonBodyFields::from_request(
            &test_context(),
            &mut req,
            true,
        ))
        .unwrap();
        assert_eq!(fields.take::<Json<u128>>("unsigned").unwrap().0, u128::MAX);
        assert_eq!(fields.take::<Json<i128>>("signed").unwrap().0, i128::MIN);
        let nested = fields.take::<Json<Wide>>("nested").unwrap().0;
        assert_eq!(nested.value, u128::from(u64::MAX) + 1);
        assert_eq!(nested.minimum, i128::MIN);
    }

    #[test]
    fn named_json_body_optional_fields_do_not_hide_invalid_input() {
        let mut req = json_request(r#"{"empty": null ,"invalid":"not a number","nullable":null}"#);
        let mut fields = futures_executor::block_on(JsonBodyFields::from_request(
            &test_context(),
            &mut req,
            true,
        ))
        .unwrap();
        assert!(
            fields
                .take::<Option<Json<u32>>>("absent")
                .unwrap()
                .is_none()
        );
        assert!(fields.take::<Option<Json<u32>>>("empty").unwrap().is_none());
        let invalid = fields.take::<Option<Json<u32>>>("invalid").unwrap_err();
        assert_eq!(
            invalid.errors[0].loc,
            crate::error::loc::body_field("invalid")
        );
        assert_eq!(invalid.errors[0].error_type, "json_type");
        assert!(
            fields
                .take::<Json<Option<u32>>>("nullable")
                .unwrap()
                .0
                .is_none()
        );
        let missing = fields.take::<Json<Option<u32>>>("required").unwrap_err();
        assert_eq!(missing.errors[0].error_type, "missing");
        assert_eq!(
            missing.errors[0].loc,
            crate::error::loc::body_field("required")
        );
    }

    #[test]
    fn named_json_body_optional_stream_keeps_limits_and_read_failures() {
        let ctx = test_context();
        let mut empty = Request::new(Method::Post, "/test");
        empty.set_body(Body::streaming(asupersync::stream::iter([Ok(Vec::new())])));
        let mut fields =
            futures_executor::block_on(JsonBodyFields::from_request(&ctx, &mut empty, false))
                .unwrap();
        assert!(
            fields
                .take::<Option<Json<u32>>>("absent")
                .unwrap()
                .is_none()
        );

        let mut oversized = json_request("");
        oversized.insert_extension(JsonConfig::new().limit(4));
        oversized.set_body(Body::streaming(asupersync::stream::iter([
            Ok(b"{\"a\"".to_vec()),
            Ok(b":1}".to_vec()),
        ])));
        assert!(matches!(
            futures_executor::block_on(JsonBodyFields::from_request(&ctx, &mut oversized, false)),
            Err(JsonExtractError::PayloadTooLarge { size: 7, limit: 4 })
        ));

        let mut failed = json_request("");
        failed.set_body(Body::streaming(asupersync::stream::iter([
            Ok(b"{}".to_vec()),
            Err(RequestBodyStreamError::ConnectionClosed),
        ])));
        assert!(matches!(
            futures_executor::block_on(JsonBodyFields::from_request(&ctx, &mut failed, false)),
            Err(JsonExtractError::ReadError { .. })
        ));
    }

    #[test]
    fn named_json_body_uses_request_json_configuration() {
        let ctx = test_context();
        let mut req = json_request(r#"{"name":"configured"}"#);
        req.headers_mut()
            .insert("content-type", b"text/custom-json; charset=utf-8".to_vec());
        req.insert_extension(
            AppState::new().with(JsonConfig::new().content_type("application/custom")),
        );
        req.insert_extension(JsonConfig::new().content_type("text/custom-json"));
        let mut fields =
            futures_executor::block_on(JsonBodyFields::from_request(&ctx, &mut req, true)).unwrap();
        assert_eq!(fields.take::<Json<String>>("name").unwrap().0, "configured");
    }

    #[test]
    fn json_config_defaults() {
        let config = JsonConfig::default();
        assert_eq!(config.get_limit(), DEFAULT_JSON_LIMIT);
    }

    #[test]
    fn json_config_custom() {
        let config = JsonConfig::new().limit(1024);
        assert_eq!(config.get_limit(), 1024);
    }

    #[test]
    fn json_request_override_and_stream_limit() {
        let ctx = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 1, 10);
        for known_length in [false, true] {
            let mut req = json_request("");
            req.insert_extension(AppState::new().with(JsonConfig::new().limit(9)));
            req.insert_extension(JsonConfig::new().limit(2));
            let chunks = asupersync::stream::iter([Ok(b"12".to_vec()), Ok(b"3".to_vec())]);
            req.set_body(if known_length {
                Body::streaming_with_size(chunks, 3)
            } else {
                Body::streaming(chunks)
            });
            assert!(matches!(
                futures_executor::block_on(Json::<u64>::from_request(&ctx, &mut req)),
                Err(JsonExtractError::PayloadTooLarge { size: 3, limit: 2 })
            ));
        }
    }

    #[test]
    fn json_deref() {
        let json = Json(42i32);
        assert_eq!(*json, 42);
    }

    #[test]
    fn json_into_inner() {
        let json = Json("hello".to_string());
        assert_eq!(json.into_inner(), "hello");
    }

    #[test]
    fn json_extract_success() {
        use serde::Deserialize;

        #[derive(Deserialize, Debug, PartialEq)]
        struct TestPayload {
            name: String,
            value: i32,
        }

        let ctx = test_context();
        let mut req = json_request(r#"{"name": "test", "value": 42}"#);

        let result = futures_executor::block_on(Json::<TestPayload>::from_request(&ctx, &mut req));
        let Json(payload) = result.unwrap();
        assert_eq!(payload.name, "test");
        assert_eq!(payload.value, 42);
    }

    #[test]
    fn json_extract_wrong_content_type() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct TestPayload {
            #[allow(dead_code)]
            name: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"text/plain".to_vec());
        req.set_body(Body::Bytes(b"{}".to_vec()));

        let result = futures_executor::block_on(Json::<TestPayload>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(JsonExtractError::UnsupportedMediaType { actual: Some(ct) })
            if ct == "text/plain"
        ));
    }

    #[test]
    fn json_extract_missing_content_type() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct TestPayload {
            #[allow(dead_code)]
            name: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.set_body(Body::Bytes(b"{}".to_vec()));

        let result = futures_executor::block_on(Json::<TestPayload>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(JsonExtractError::UnsupportedMediaType { actual: None })
        ));
    }

    #[test]
    fn json_extract_invalid_json() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct TestPayload {
            #[allow(dead_code)]
            name: String,
        }

        let ctx = test_context();
        let mut req = json_request(r#"{"name": invalid}"#);

        let result = futures_executor::block_on(Json::<TestPayload>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(JsonExtractError::DeserializeError { .. })
        ));
    }

    #[test]
    fn json_extract_application_json_charset() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct TestPayload {
            value: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json; charset=utf-8".to_vec());
        req.set_body(Body::Bytes(b"{\"value\": 123}".to_vec()));

        let result = futures_executor::block_on(Json::<TestPayload>::from_request(&ctx, &mut req));
        let Json(payload) = result.unwrap();
        assert_eq!(payload.value, 123);
    }

    #[test]
    fn json_extract_vendor_json() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct TestPayload {
            value: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        // Vendor media types like application/vnd.api+json should work
        req.headers_mut()
            .insert("content-type", b"application/vnd.api+json".to_vec());
        req.set_body(Body::Bytes(b"{\"value\": 456}".to_vec()));

        let result = futures_executor::block_on(Json::<TestPayload>::from_request(&ctx, &mut req));
        let Json(payload) = result.unwrap();
        assert_eq!(payload.value, 456);
    }

    #[test]
    fn json_error_display() {
        let err = JsonExtractError::UnsupportedMediaType {
            actual: Some("text/html".to_string()),
        };
        assert!(err.to_string().contains("text/html"));

        let err = JsonExtractError::PayloadTooLarge {
            size: 2000,
            limit: 1000,
        };
        assert!(err.to_string().contains("2000"));
        assert!(err.to_string().contains("1000"));

        let err = JsonExtractError::DeserializeError {
            message: "unexpected token".to_string(),
            line: Some(1),
            column: Some(10),
        };
        assert!(err.to_string().contains("line 1"));
        assert!(err.to_string().contains("column 10"));
    }
}

// ============================================================================
// Path Parameter Extractor
// ============================================================================

/// Extracted path parameters stored in request extensions.
///
/// This type is set by the router after matching a route and extracting
/// path parameters. The [`Path`] extractor retrieves this from the request.
///
/// # Example
///
/// For a route `/users/{user_id}/posts/{post_id}` matched against
/// `/users/42/posts/99`, this contains:
/// `[("user_id", "42"), ("post_id", "99")]`
#[derive(Debug, Clone, Default)]
pub struct PathParams(pub Vec<(String, String)>);

impl PathParams {
    /// Deserialize one named capture using the same conversion and error rules
    /// as a named field in a `Path<T>` model.
    pub fn extract_named<T: DeserializeOwned>(
        req: &Request,
        name: &str,
    ) -> Result<T, PathExtractError> {
        let params = req
            .get_extension::<Self>()
            .ok_or(PathExtractError::MissingPathParams)?;
        let value = params
            .get(name)
            .ok_or_else(|| PathExtractError::MissingParam {
                name: name.to_owned(),
            })?;
        T::deserialize(PathValueDeserializer::new(name, value)).map_err(|error| match error {
            PathExtractError::DeserializeError { message } => PathExtractError::InvalidValue {
                name: name.to_owned(),
                value: value.to_owned(),
                expected: std::any::type_name::<T>(),
                message,
            },
            other => other,
        })
    }

    /// Create empty path parameters.
    #[must_use]
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Create from a vector of name-value pairs.
    #[must_use]
    pub fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self(pairs)
    }

    /// Get a parameter value by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// Get all parameters as a slice.
    #[must_use]
    pub fn as_slice(&self) -> &[(String, String)] {
        &self.0
    }

    /// Returns true if there are no parameters.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of parameters.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// Path parameter extractor.
///
/// Extracts path parameters from the URL and deserializes them to type `T`.
///
/// # Supported Types
///
/// - **Single value**: `Path<i64>` extracts the first (or only) path parameter
/// - **Tuple**: `Path<(String, i64)>` extracts parameters in order
/// - **Struct**: `Path<MyParams>` extracts parameters by field name
///
/// # Error Responses
///
/// - **500 Internal Server Error**: Path parameters not set by router (server bug)
/// - **422 Unprocessable Entity**: Parameter missing or type conversion failed
///
/// # Examples
///
/// ## Single Parameter
///
/// ```ignore
/// #[get("/users/{id}")]
/// async fn get_user(Path(id): Path<i64>) -> impl IntoResponse {
///     format!("User ID: {id}")
/// }
/// ```
///
/// ## Multiple Parameters (Tuple)
///
/// ```ignore
/// #[get("/users/{user_id}/posts/{post_id}")]
/// async fn get_post(Path((user_id, post_id)): Path<(i64, i64)>) -> impl IntoResponse {
///     format!("User {user_id}, Post {post_id}")
/// }
/// ```
///
/// ## Struct Extraction
///
/// ```ignore
/// #[derive(Deserialize)]
/// struct PostPath {
///     user_id: i64,
///     post_id: i64,
/// }
///
/// #[get("/users/{user_id}/posts/{post_id}")]
/// async fn get_post(Path(path): Path<PostPath>) -> impl IntoResponse {
///     format!("User {}, Post {}", path.user_id, path.post_id)
/// }
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct Path<T>(pub T);

impl<T> Path<T> {
    /// Unwrap the inner value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for Path<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Path<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// The case-sensitive capture selected by a [`PathParam`].
pub trait PathName {
    /// Name used for extraction and in the route's OpenAPI operation.
    const NAME: &'static str;
}

/// Extract one named path capture without depending on its position.
///
/// This is useful for reusable dependencies and routers whose prefixes add
/// other captures. Route and provider macros lower `#[path]` arguments to this
/// extractor. Unlike query parameters, a path capture must always exist in the
/// finalized route, even when the extractor is wrapped in `Option`.
#[derive(Debug, Clone)]
pub struct PathParam<T, N> {
    /// The deserialized value.
    pub value: T,
    marker: std::marker::PhantomData<N>,
}

impl<T, N> PathParam<T, N> {
    /// Unwrap the extracted value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T, N> Deref for PathParam<T, N> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T, N> DerefMut for PathParam<T, N> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

impl<T: DeserializeOwned, N: PathName> FromRequest for PathParam<T, N> {
    type Error = PathExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn validation_location() -> Vec<crate::error::LocItem> {
        crate::error::loc::path(N::NAME)
    }

    fn register_dependency_inputs(entry: crate::RouteEntry) -> crate::RouteEntry {
        entry.bind_path_parameters(&[N::NAME])
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        Ok(Self {
            value: PathParams::extract_named(req, N::NAME)?,
            marker: std::marker::PhantomData,
        })
    }
}

/// Error returned when path extraction fails.
#[derive(Debug)]
pub enum PathExtractError {
    /// Path parameters not available in request extensions.
    /// This indicates a server configuration error (router not setting params).
    MissingPathParams,
    /// A required parameter was not found.
    MissingParam {
        /// The parameter name that was missing.
        name: String,
    },
    /// Parameter value could not be converted to the expected type.
    InvalidValue {
        /// The parameter name.
        name: String,
        /// The actual value that couldn't be converted.
        value: String,
        /// Description of the expected type.
        expected: &'static str,
        /// Additional error details.
        message: String,
    },
    /// Deserialization error (e.g., wrong number of parameters for tuple).
    DeserializeError {
        /// The error message.
        message: String,
    },
}

impl fmt::Display for PathExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPathParams => {
                write!(f, "Path parameters not available in request")
            }
            Self::MissingParam { name } => {
                write!(f, "Missing path parameter: {name}")
            }
            Self::InvalidValue {
                name,
                value,
                expected,
                message,
            } => {
                write!(
                    f,
                    "Invalid value for path parameter '{name}': expected {expected}, got '{value}': {message}"
                )
            }
            Self::DeserializeError { message } => {
                write!(f, "Path deserialization error: {message}")
            }
        }
    }
}

impl std::error::Error for PathExtractError {}

impl IntoResponse for PathExtractError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        Ok(match self {
            Self::MissingPathParams => return Err(self),
            Self::MissingParam { name } => ValidationErrors::single(
                ValidationError::missing(crate::error::loc::path(&name))
                    .with_msg("Path parameter is required"),
            ),
            Self::InvalidValue {
                name,
                value,
                expected,
                message,
            } => ValidationErrors::single(
                ValidationError::type_error(crate::error::loc::path(&name), &expected)
                    .with_msg(format!("Expected {expected}: {message}"))
                    .with_input(serde_json::Value::String(value)),
            ),
            Self::DeserializeError { message } => ValidationErrors::single(
                ValidationError::new(
                    crate::error::error_types::VALUE_ERROR,
                    vec![crate::error::LocItem::field("path")],
                )
                .with_msg(message),
            ),
        })
    }

    fn into_response(self) -> crate::response::Response {
        match self.into_validation_errors() {
            Ok(errors) => errors.into_response(),
            // Server bug - path params should always be set by router.
            Err(_) => HttpError::internal()
                .with_detail("Path parameters not available")
                .into_response(),
        }
    }
}

impl<T: DeserializeOwned> FromRequest for Path<T> {
    type Error = PathExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn validation_location() -> Vec<crate::error::LocItem> {
        vec![crate::error::LocItem::field("path")]
    }

    fn register_dependency_inputs(entry: crate::RouteEntry) -> crate::RouteEntry {
        entry.bind_all_path_parameters()
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        // Get path params from request extensions
        let params = req
            .get_extension::<PathParams>()
            .ok_or(PathExtractError::MissingPathParams)?
            .clone();

        // Deserialize using our custom deserializer
        let value = T::deserialize(PathDeserializer::new(&params))?;

        Ok(Path(value))
    }
}

// ============================================================================
// Path Parameter Deserializer
// ============================================================================

/// Custom serde deserializer for path parameters.
///
/// Handles three modes:
/// - Single value: Deserializes the first parameter value
/// - Sequence (tuple): Deserializes parameters in order
/// - Map (struct): Deserializes parameters by name
struct PathDeserializer<'de> {
    params: &'de PathParams,
}

impl<'de> PathDeserializer<'de> {
    fn new(params: &'de PathParams) -> Self {
        Self { params }
    }
}

impl<'de> Deserializer<'de> for PathDeserializer<'de> {
    type Error = PathExtractError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Default: try as map (struct)
        self.deserialize_map(visitor)
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let b = value
            .parse::<bool>()
            .map_err(|_| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "boolean",
                message: "expected 'true' or 'false'".to_string(),
            })?;
        visitor.visit_bool(b)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i8>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "i8",
                message: e.to_string(),
            })?;
        visitor.visit_i8(n)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i16>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "i16",
                message: e.to_string(),
            })?;
        visitor.visit_i16(n)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i32>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "i32",
                message: e.to_string(),
            })?;
        visitor.visit_i32(n)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i64>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "i64",
                message: e.to_string(),
            })?;
        visitor.visit_i64(n)
    }

    fn deserialize_i128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i128>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "i128",
                message: e.to_string(),
            })?;
        visitor.visit_i128(n)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u8>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "u8",
                message: e.to_string(),
            })?;
        visitor.visit_u8(n)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u16>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "u16",
                message: e.to_string(),
            })?;
        visitor.visit_u16(n)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u32>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "u32",
                message: e.to_string(),
            })?;
        visitor.visit_u32(n)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u64>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "u64",
                message: e.to_string(),
            })?;
        visitor.visit_u64(n)
    }

    fn deserialize_u128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u128>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "u128",
                message: e.to_string(),
            })?;
        visitor.visit_u128(n)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<f32>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "f32",
                message: e.to_string(),
            })?;
        visitor.visit_f32(n)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<f64>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "f64",
                message: e.to_string(),
            })?;
        visitor.visit_f64(n)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let mut chars = value.chars();
        let c = chars.next().ok_or_else(|| PathExtractError::InvalidValue {
            name: self.get_first_name(),
            value: value.to_string(),
            expected: "char",
            message: "empty string".to_string(),
        })?;
        if chars.next().is_some() {
            return Err(PathExtractError::InvalidValue {
                name: self.get_first_name(),
                value: value.to_string(),
                expected: "char",
                message: "expected single character".to_string(),
            });
        }
        visitor.visit_char(c)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_str(value)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_string(value.to_string())
    }

    fn deserialize_bytes<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "bytes deserialization not supported for path parameters".to_string(),
        })
    }

    fn deserialize_byte_buf<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "byte_buf deserialization not supported for path parameters".to_string(),
        })
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Path params are always present, so always Some
        visitor.visit_some(self)
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_seq(PathSeqAccess::new(self.params))
    }

    fn deserialize_tuple<V>(self, _len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_seq(PathSeqAccess::new(self.params))
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_seq(PathSeqAccess::new(self.params))
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_map(PathMapAccess::new(self.params))
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_map(PathMapAccess::new(self.params))
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_enum(value.into_deserializer())
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

impl PathDeserializer<'_> {
    fn get_single_value(&self) -> Result<&str, PathExtractError> {
        self.params
            .0
            .first()
            .map(|(_, v)| v.as_str())
            .ok_or_else(|| PathExtractError::DeserializeError {
                message: "no path parameters available".to_string(),
            })
    }

    fn get_first_name(&self) -> String {
        self.params
            .0
            .first()
            .map_or_else(|| "unknown".to_string(), |(n, _)| n.clone())
    }
}

impl de::Error for PathExtractError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        PathExtractError::DeserializeError {
            message: msg.to_string(),
        }
    }
}

/// Sequence access for deserializing tuples from path params.
struct PathSeqAccess<'de> {
    params: &'de PathParams,
    index: usize,
}

impl<'de> PathSeqAccess<'de> {
    fn new(params: &'de PathParams) -> Self {
        Self { params, index: 0 }
    }
}

impl<'de> SeqAccess<'de> for PathSeqAccess<'de> {
    type Error = PathExtractError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        if self.index >= self.params.0.len() {
            return Ok(None);
        }

        let (name, value) = &self.params.0[self.index];
        self.index += 1;

        seed.deserialize(PathValueDeserializer::new(name, value))
            .map(Some)
    }
}

/// Map access for deserializing structs from path params.
struct PathMapAccess<'de> {
    params: &'de PathParams,
    index: usize,
}

impl<'de> PathMapAccess<'de> {
    fn new(params: &'de PathParams) -> Self {
        Self { params, index: 0 }
    }
}

impl<'de> MapAccess<'de> for PathMapAccess<'de> {
    type Error = PathExtractError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: de::DeserializeSeed<'de>,
    {
        if self.index >= self.params.0.len() {
            return Ok(None);
        }

        let (name, _) = &self.params.0[self.index];
        seed.deserialize(name.as_str().into_deserializer())
            .map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: de::DeserializeSeed<'de>,
    {
        let (name, value) = &self.params.0[self.index];
        self.index += 1;

        seed.deserialize(PathValueDeserializer::new(name, value))
    }
}

/// Deserializer for a single path parameter value.
struct PathValueDeserializer<'de> {
    name: &'de str,
    value: &'de str,
}

impl<'de> PathValueDeserializer<'de> {
    fn new(name: &'de str, value: &'de str) -> Self {
        Self { name, value }
    }
}

impl<'de> Deserializer<'de> for PathValueDeserializer<'de> {
    type Error = PathExtractError;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Default to string
        visitor.visit_str(self.value)
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let b = self
            .value
            .parse::<bool>()
            .map_err(|_| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "boolean",
                message: "expected 'true' or 'false'".to_string(),
            })?;
        visitor.visit_bool(b)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i8>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "i8",
                message: e.to_string(),
            })?;
        visitor.visit_i8(n)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i16>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "i16",
                message: e.to_string(),
            })?;
        visitor.visit_i16(n)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i32>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "i32",
                message: e.to_string(),
            })?;
        visitor.visit_i32(n)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i64>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "i64",
                message: e.to_string(),
            })?;
        visitor.visit_i64(n)
    }

    fn deserialize_i128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i128>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "i128",
                message: e.to_string(),
            })?;
        visitor.visit_i128(n)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u8>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "u8",
                message: e.to_string(),
            })?;
        visitor.visit_u8(n)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u16>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "u16",
                message: e.to_string(),
            })?;
        visitor.visit_u16(n)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u32>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "u32",
                message: e.to_string(),
            })?;
        visitor.visit_u32(n)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u64>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "u64",
                message: e.to_string(),
            })?;
        visitor.visit_u64(n)
    }

    fn deserialize_u128<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u128>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "u128",
                message: e.to_string(),
            })?;
        visitor.visit_u128(n)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<f32>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "f32",
                message: e.to_string(),
            })?;
        visitor.visit_f32(n)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<f64>()
            .map_err(|e| PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "f64",
                message: e.to_string(),
            })?;
        visitor.visit_f64(n)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let mut chars = self.value.chars();
        let c = chars.next().ok_or_else(|| PathExtractError::InvalidValue {
            name: self.name.to_string(),
            value: self.value.to_string(),
            expected: "char",
            message: "empty string".to_string(),
        })?;
        if chars.next().is_some() {
            return Err(PathExtractError::InvalidValue {
                name: self.name.to_string(),
                value: self.value.to_string(),
                expected: "char",
                message: "expected single character".to_string(),
            });
        }
        visitor.visit_char(c)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(self.value)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_string(self.value.to_string())
    }

    fn deserialize_bytes<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "bytes deserialization not supported for path parameters".to_string(),
        })
    }

    fn deserialize_byte_buf<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "byte_buf deserialization not supported for path parameters".to_string(),
        })
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_some(self)
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "sequence deserialization not supported for single path parameter".to_string(),
        })
    }

    fn deserialize_tuple<V>(self, _len: usize, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "tuple deserialization not supported for single path parameter".to_string(),
        })
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        _len: usize,
        _visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "tuple struct deserialization not supported for single path parameter"
                .to_string(),
        })
    }

    fn deserialize_map<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "map deserialization not supported for single path parameter".to_string(),
        })
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        _visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(PathExtractError::DeserializeError {
            message: "struct deserialization not supported for single path parameter".to_string(),
        })
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_enum(self.value.into_deserializer())
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(self.value)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

// ============================================================================
// Query String Extractor
// ============================================================================

/// Query string extractor.
///
/// Extracts and deserializes query string parameters into a typed struct.
/// This extractor uses serde for deserialization, so the target type must
/// implement `DeserializeOwned`.
///
/// # Features
///
/// - **Optional fields**: Use `Option<T>` for optional parameters
/// - **Multi-value**: Use `Vec<T>` for parameters that appear multiple times
/// - **Default values**: Use `#[serde(default)]` for default values
/// - **Percent-decoding**: Values are automatically percent-decoded
///
/// # Example
///
/// ```ignore
/// use fastapi_core::Query;
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct SearchParams {
///     q: String,                      // Required
///     page: Option<i32>,              // Optional
///     #[serde(default)]
///     limit: i32,                     // Default (0)
///     tags: Vec<String>,              // Multi-value: ?tags=a&tags=b
/// }
///
/// #[get("/search")]
/// async fn search(cx: &Cx, params: Query<SearchParams>) -> impl IntoResponse {
///     // Access the inner value via params.0 or *params
///     let query = &params.q;
///     // ...
/// }
/// ```
///
/// # Error Handling
///
/// Returns HTTP 422 (Unprocessable Entity) when:
/// - Required fields are missing
/// - Type conversion fails (e.g., "abc" to i32)
/// - Serde deserialization fails
#[derive(Debug, Clone, Copy, Default)]
pub struct Query<T>(pub T);

impl<T> Query<T> {
    /// Create a new Query extractor with the given value.
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// Consume the extractor and return the inner value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for Query<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Query<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// The decoded, case-sensitive key selected by a [`QueryParam`].
pub trait QueryName {
    /// Name used both for extraction and in the route's OpenAPI operation.
    const NAME: &'static str;
}

/// Extract a single named query parameter. Scalars read its first value and
/// sequences read all its values in arrival order. Wrap the extractor in
/// `Option` to allow an absent parameter.
#[derive(Debug, Clone)]
pub struct QueryParam<T, N> {
    /// The deserialized value.
    pub value: T,
    marker: std::marker::PhantomData<N>,
}

impl<T, N> QueryParam<T, N> {
    /// Unwrap the extracted value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T, N> Deref for QueryParam<T, N> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: DeserializeOwned, N: QueryName> FromRequest for QueryParam<T, N> {
    type Error = QueryExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn validation_location() -> Vec<crate::error::LocItem> {
        crate::error::loc::query(N::NAME)
    }

    async fn from_request_optional(
        _ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        let params = QueryParams::for_request(req);
        let values = params.get_all(N::NAME);
        let Some(&first) = values.first() else {
            return Ok(None);
        };
        let value =
            T::deserialize(QueryFieldDeserializer::new(N::NAME, values)).map_err(|error| {
                match error {
                    QueryExtractError::DeserializeError { message } => {
                        QueryExtractError::InvalidValue {
                            name: N::NAME.to_owned(),
                            value: first.to_owned(),
                            expected: std::any::type_name::<T>(),
                            message,
                        }
                    }
                    other => other,
                }
            })?;
        Ok(Some(Self {
            value,
            marker: std::marker::PhantomData,
        }))
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        Self::from_request_optional(ctx, req).await?.ok_or_else(|| {
            QueryExtractError::MissingParam {
                name: N::NAME.to_owned(),
            }
        })
    }
}

/// Error type for query string extraction failures.
#[derive(Debug)]
pub enum QueryExtractError {
    /// A required parameter is missing.
    MissingParam { name: String },
    /// A parameter value could not be converted to the expected type.
    InvalidValue {
        name: String,
        value: String,
        expected: &'static str,
        message: String,
    },
    /// Serde deserialization failed.
    DeserializeError { message: String },
}

impl fmt::Display for QueryExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingParam { name } => {
                write!(f, "Missing required query parameter: {}", name)
            }
            Self::InvalidValue {
                name,
                value,
                expected,
                message,
            } => {
                write!(
                    f,
                    "Invalid value '{}' for query parameter '{}' (expected {}): {}",
                    value, name, expected, message
                )
            }
            Self::DeserializeError { message } => {
                write!(f, "Query deserialization error: {}", message)
            }
        }
    }
}

impl std::error::Error for QueryExtractError {}

impl de::Error for QueryExtractError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Self::DeserializeError {
            message: msg.to_string(),
        }
    }

    fn missing_field(field: &'static str) -> Self {
        Self::MissingParam {
            name: field.to_string(),
        }
    }
}

impl QueryExtractError {
    /// URL query strings and form bodies share typed text deserialization.
    fn into_validation_errors(self, source: &str) -> ValidationErrors {
        let field_location = |name: &str| {
            vec![
                crate::error::LocItem::field(source),
                crate::error::LocItem::field(name),
            ]
        };
        match self {
            Self::MissingParam { name } => ValidationErrors::single(
                ValidationError::missing(field_location(&name)).with_msg(if source == "query" {
                    "Query parameter is required"
                } else {
                    "Field required"
                }),
            ),
            Self::InvalidValue {
                name,
                value,
                expected,
                message,
            } => ValidationErrors::single(
                ValidationError::type_error(field_location(&name), &expected)
                    .with_msg(format!("Expected {expected}: {message}"))
                    .with_input(serde_json::Value::String(value)),
            ),
            Self::DeserializeError { message } => ValidationErrors::single(
                ValidationError::new(
                    crate::error::error_types::VALUE_ERROR,
                    vec![crate::error::LocItem::field(source)],
                )
                .with_msg(message),
            ),
        }
    }
}

impl IntoResponse for QueryExtractError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        Ok(self.into_validation_errors("query"))
    }

    fn into_response(self) -> crate::response::Response {
        self.into_validation_errors("query").into_response()
    }
}

/// Stored query parameters for extraction.
///
/// Similar to `PathParams` but handles multi-value parameters.
/// Stored in request extensions by the framework.
#[derive(Debug, Clone, Default)]
pub struct QueryParams {
    /// Params stored as Vec to preserve order and handle duplicates.
    params: Vec<(String, String)>,
}

impl QueryParams {
    fn for_request(req: &Request) -> std::borrow::Cow<'_, Self> {
        req.get_extension::<Self>().map_or_else(
            || std::borrow::Cow::Owned(Self::parse(req.query().unwrap_or_default())),
            std::borrow::Cow::Borrowed,
        )
    }

    /// Create empty query params.
    pub fn new() -> Self {
        Self { params: Vec::new() }
    }

    /// Create from a vector of key-value pairs.
    pub fn from_pairs(pairs: Vec<(String, String)>) -> Self {
        Self { params: pairs }
    }

    /// Parse from a query string (without leading '?').
    pub fn parse(query: &str) -> Self {
        let pairs: Vec<(String, String)> = query
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|pair| {
                if let Some(eq_pos) = pair.find('=') {
                    let key = &pair[..eq_pos];
                    let value = &pair[eq_pos + 1..];
                    (
                        percent_decode(key).into_owned(),
                        percent_decode(value).into_owned(),
                    )
                } else {
                    // Key without value: "flag" -> ("flag", "")
                    (percent_decode(pair).into_owned(), String::new())
                }
            })
            .collect();
        Self { params: pairs }
    }

    /// Get the first value for a key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Get all values for a key.
    pub fn get_all(&self, key: &str) -> Vec<&str> {
        self.params
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// Check if a key exists.
    pub fn contains(&self, key: &str) -> bool {
        self.params.iter().any(|(k, _)| k == key)
    }

    /// Get all key-value pairs.
    pub fn pairs(&self) -> &[(String, String)] {
        &self.params
    }

    /// Get iterator over unique keys.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        let mut seen = std::collections::HashSet::new();
        self.params.iter().filter_map(move |(k, _)| {
            if seen.insert(k.as_str()) {
                Some(k.as_str())
            } else {
                None
            }
        })
    }

    /// Return the number of parameters (including duplicates).
    pub fn len(&self) -> usize {
        self.params.len()
    }

    /// Check if empty.
    pub fn is_empty(&self) -> bool {
        self.params.is_empty()
    }
}

/// Percent-decode a string.
///
/// Returns a `Cow::Borrowed` if no decoding was needed,
/// or `Cow::Owned` if percent sequences were decoded.
fn percent_decode(s: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;

    // Fast path: no encoding
    if !s.contains('%') && !s.contains('+') {
        return Cow::Borrowed(s);
    }

    let mut result = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                // Try to decode hex pair
                if let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                    result.push(hi << 4 | lo);
                    i += 3;
                } else {
                    // Invalid hex, keep as-is
                    result.push(b'%');
                    i += 1;
                }
            }
            b'+' => {
                // Plus as space (application/x-www-form-urlencoded)
                result.push(b' ');
                i += 1;
            }
            b => {
                result.push(b);
                i += 1;
            }
        }
    }

    Cow::Owned(String::from_utf8_lossy(&result).into_owned())
}

/// Convert a hex digit to its numeric value.
fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

impl<T: DeserializeOwned> FromRequest for Query<T> {
    type Error = QueryExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    async fn from_request_optional(
        _ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        let params = QueryParams::for_request(req);
        <Option<T> as serde::Deserialize>::deserialize(QueryDeserializer::new(&params))
            .map(|value| value.map(Query))
    }

    fn validation_location() -> Vec<crate::error::LocItem> {
        vec![crate::error::LocItem::field("query")]
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let params = QueryParams::for_request(req);
        let value = T::deserialize(QueryDeserializer::new(&params))?;

        Ok(Query(value))
    }
}

// ============================================================================
// Pagination
// ============================================================================

/// Default page number used when `page` is not provided.
pub const DEFAULT_PAGE: u64 = 1;
/// Default items-per-page used when `per_page` is not provided.
pub const DEFAULT_PER_PAGE: u64 = 20;
/// Maximum allowed `per_page` value.
pub const MAX_PER_PAGE: u64 = 100;

/// Pagination extractor configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaginationConfig {
    default_page: u64,
    default_per_page: u64,
    max_per_page: u64,
}

impl Default for PaginationConfig {
    fn default() -> Self {
        Self {
            default_page: DEFAULT_PAGE,
            default_per_page: DEFAULT_PER_PAGE,
            max_per_page: MAX_PER_PAGE,
        }
    }
}

impl PaginationConfig {
    /// Create a config with defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the default page.
    #[must_use]
    pub fn default_page(mut self, page: u64) -> Self {
        self.default_page = page;
        self
    }

    /// Set the default per-page.
    #[must_use]
    pub fn default_per_page(mut self, per_page: u64) -> Self {
        self.default_per_page = per_page;
        self
    }

    /// Set the maximum per-page.
    #[must_use]
    pub fn max_per_page(mut self, max: u64) -> Self {
        self.max_per_page = max;
        self
    }

    pub(crate) fn parameters(self) -> [fastapi_openapi::Parameter; 2] {
        use fastapi_openapi::{Parameter, ParameterLocation, Schema};

        let parameter = |name: &str, default: u64, maximum: u64| {
            // Keep the JSON Schema default alongside the exact integer limits.
            let schema = Schema::Raw(serde_json::Map::from_iter([
                ("type".into(), "integer".into()),
                ("format".into(), "uint64".into()),
                ("minimum".into(), 1.into()),
                ("maximum".into(), maximum.into()),
                ("default".into(), default.into()),
            ]));
            Parameter {
                name: name.to_owned(),
                location: ParameterLocation::Query,
                required: false,
                schema: Some(schema),
                title: None,
                description: None,
                deprecated: false,
                example: None,
                examples: std::collections::HashMap::new(),
            }
        };
        [
            parameter("page", self.default_page, u64::MAX),
            parameter("per_page", self.default_per_page, self.max_per_page),
        ]
    }
}

#[derive(serde::Deserialize)]
struct PaginationParams {
    page: Option<u64>,
    per_page: Option<u64>,
}

/// Pagination extractor: reads `?page=` and `?per_page=` from the query string.
///
/// Set `PaginationConfig` in application state to configure both extraction
/// and OpenAPI. A request extension overrides those settings for that request.
///
/// Defaults:
/// - `page`: 1
/// - `per_page`: 20
/// - `per_page` max: 100
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pagination {
    page: u64,
    per_page: u64,
}

impl Pagination {
    #[must_use]
    pub fn page(&self) -> u64 {
        self.page
    }

    #[must_use]
    pub fn per_page(&self) -> u64 {
        self.per_page
    }

    /// Alias for `per_page()` for common DB APIs.
    #[must_use]
    pub fn limit(&self) -> u64 {
        self.per_page
    }

    /// Zero-based offset (`(page - 1) * per_page`).
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.page.saturating_sub(1).saturating_mul(self.per_page)
    }
}

impl FromRequest for Pagination {
    type Error = QueryExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn register_dependency_inputs(entry: crate::RouteEntry) -> crate::RouteEntry {
        entry.pagination_schema()
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let config = extractor_config::<PaginationConfig>(req)
            .copied()
            .unwrap_or_default();

        let Query(params) = Query::<PaginationParams>::from_request(ctx, req).await?;

        let page = params.page.unwrap_or(config.default_page);
        if page == 0 {
            return Err(QueryExtractError::InvalidValue {
                name: "page".to_string(),
                value: "0".to_string(),
                expected: "u64",
                message: "must be >= 1".to_string(),
            });
        }

        let per_page = params.per_page.unwrap_or(config.default_per_page);
        if per_page == 0 {
            return Err(QueryExtractError::InvalidValue {
                name: "per_page".to_string(),
                value: "0".to_string(),
                expected: "u64",
                message: "must be >= 1".to_string(),
            });
        }
        if per_page > config.max_per_page {
            return Err(QueryExtractError::InvalidValue {
                name: "per_page".to_string(),
                value: per_page.to_string(),
                expected: "u64",
                message: format!("must be <= {}", config.max_per_page),
            });
        }

        Ok(Self { page, per_page })
    }
}

/// Generic paginated response payload.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
    pub total_pages: u64,
}

impl<T: fastapi_openapi::JsonSchema> fastapi_openapi::JsonSchema for Page<T> {
    fn schema() -> fastapi_openapi::Schema {
        fastapi_openapi::SchemaGenerator::json_schema::<Self>()
    }

    fn schema_with(generator: &fastapi_openapi::SchemaGenerator) -> fastapi_openapi::Schema {
        // Keep generic pages inline and resolve their items in the caller's
        // graph, including output-only properties and recursive references.
        let fields = ["items", "total", "page", "per_page", "total_pages"];
        let properties = fields
            .into_iter()
            .map(|name| {
                let schema = if name == "items" {
                    generator.subschema::<Vec<T>>()
                } else {
                    generator.subschema::<u64>()
                };
                (name.to_owned(), schema)
            })
            .collect();
        fastapi_openapi::Schema::object(properties, fields.map(str::to_owned).into())
    }
}

impl<T> Page<T> {
    #[must_use]
    pub fn new(items: Vec<T>, total: u64, page: u64, per_page: u64) -> Self {
        let total_pages = if per_page == 0 {
            0
        } else {
            total.div_ceil(per_page)
        };
        Self {
            items,
            total,
            page,
            per_page,
            total_pages,
        }
    }
}

// ============================================================================
// Query String Deserializer
// ============================================================================

/// Custom serde deserializer for query string parameters.
///
/// Handles:
/// - Single values: Deserializes from first matching parameter
/// - Sequences (Vec): Collects all values for a parameter
/// - Maps/Structs: Deserializes parameters by name
/// - Options: Missing parameters become None
struct QueryDeserializer<'de> {
    params: &'de QueryParams,
}

impl<'de> QueryDeserializer<'de> {
    fn new(params: &'de QueryParams) -> Self {
        Self { params }
    }
}

impl<'de> Deserializer<'de> for QueryDeserializer<'de> {
    type Error = QueryExtractError;

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        QueryValueDeserializer::new(self.get_single_value()?, None).deserialize_i128(visitor)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        QueryValueDeserializer::new(self.get_single_value()?, None).deserialize_u128(visitor)
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Default: try as map (struct)
        self.deserialize_map(visitor)
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .params
            .pairs()
            .first()
            .map(|(_, v)| v.as_str())
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: "value".to_string(),
            })?;

        let b = parse_bool(value).map_err(|msg| QueryExtractError::InvalidValue {
            name: "value".to_string(),
            value: value.to_string(),
            expected: "bool",
            message: msg,
        })?;
        visitor.visit_bool(b)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i8>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "i8",
                message: e.to_string(),
            })?;
        visitor.visit_i8(n)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i16>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "i16",
                message: e.to_string(),
            })?;
        visitor.visit_i16(n)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "i32",
                message: e.to_string(),
            })?;
        visitor.visit_i32(n)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<i64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "i64",
                message: e.to_string(),
            })?;
        visitor.visit_i64(n)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u8>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "u8",
                message: e.to_string(),
            })?;
        visitor.visit_u8(n)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u16>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "u16",
                message: e.to_string(),
            })?;
        visitor.visit_u16(n)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "u32",
                message: e.to_string(),
            })?;
        visitor.visit_u32(n)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<u64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "u64",
                message: e.to_string(),
            })?;
        visitor.visit_u64(n)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<f32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "f32",
                message: e.to_string(),
            })?;
        visitor.visit_f32(n)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let n = value
            .parse::<f64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "f64",
                message: e.to_string(),
            })?;
        visitor.visit_f64(n)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        let mut chars = value.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => visitor.visit_char(c),
            _ => Err(QueryExtractError::InvalidValue {
                name: "value".to_string(),
                value: value.to_string(),
                expected: "char",
                message: "expected single character".to_string(),
            }),
        }
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_str(value)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_string(value.to_owned())
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_bytes(value.as_bytes())
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_byte_buf(value.as_bytes().to_vec())
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // For top-level option, check if we have any params
        if self.params.is_empty() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // For a sequence at the top level, use all values
        let values: Vec<&str> = self
            .params
            .pairs()
            .iter()
            .map(|(_, v)| v.as_str())
            .collect();
        visitor.visit_seq(QuerySeqAccess::new(values))
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // For a tuple, use values in order
        let values: Vec<&str> = self
            .params
            .pairs()
            .iter()
            .map(|(_, v)| v.as_str())
            .collect();
        QuerySeqAccess::new(values).visit_tuple(len, visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Group once in wire order. Looking up every key by scanning the
        // original pairs makes deserializing a wide query quadratic.
        let mut indices = std::collections::HashMap::new();
        let mut fields: Vec<(&str, QueryFieldDeserializer<'de>)> = Vec::new();
        for (key, value) in self.params.pairs() {
            let index = *indices.entry(key.as_str()).or_insert_with(|| {
                fields.push((key, QueryFieldDeserializer::new(key, Vec::new())));
                fields.len() - 1
            });
            fields[index].1.values.push(value);
        }
        visitor.visit_map(de::value::MapDeserializer::new(fields.into_iter()))
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // For enum, use the first value as a unit variant name
        let value = self.get_single_value()?;
        visitor.visit_enum(value.into_deserializer())
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self.get_single_value()?;
        visitor.visit_str(value)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

impl<'de> QueryDeserializer<'de> {
    fn get_single_value(&self) -> Result<&'de str, QueryExtractError> {
        self.params
            .pairs()
            .first()
            .map(|(_, v)| v.as_str())
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: "value".to_string(),
            })
    }
}

/// Helper to parse boolean from string.
fn parse_bool(s: &str) -> Result<bool, String> {
    match s.to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" | "" => Ok(false),
        _ => Err(format!("cannot parse '{}' as boolean", s)),
    }
}

/// Sequence access for deserializing arrays/vectors from query params.
struct QuerySeqAccess<'de> {
    values: Vec<&'de str>,
    index: usize,
    name: Option<&'de str>,
}

impl<'de> QuerySeqAccess<'de> {
    fn new(values: Vec<&'de str>) -> Self {
        Self::with_name(values, None)
    }

    fn with_name(values: Vec<&'de str>, name: Option<&'de str>) -> Self {
        Self {
            values,
            index: 0,
            name,
        }
    }

    fn visit_tuple<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, QueryExtractError> {
        // Serde's array and tuple visitors consume exactly len elements. Check
        // for a surplus here so that the first unexpected value cannot disappear.
        if let Some(extra) = self.values.get(len) {
            return Err(QueryExtractError::InvalidValue {
                name: self.name.unwrap_or("value").to_owned(),
                value: (*extra).to_owned(),
                expected: "fixed-length sequence",
                message: format!("expected {len} values, received {}", self.values.len()),
            });
        }
        visitor.visit_seq(self)
    }
}

impl<'de> SeqAccess<'de> for QuerySeqAccess<'de> {
    type Error = QueryExtractError;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: de::DeserializeSeed<'de>,
    {
        if self.index >= self.values.len() {
            return Ok(None);
        }

        let value = self.values[self.index];
        self.index += 1;

        seed.deserialize(QueryValueDeserializer::new(value, self.name))
            .map(Some)
            .map_err(|error| match (self.name, error) {
                (Some(name), QueryExtractError::DeserializeError { message }) => {
                    QueryExtractError::InvalidValue {
                        name: name.to_owned(),
                        value: value.to_owned(),
                        expected: std::any::type_name::<T::Value>(),
                        message,
                    }
                }
                (_, error) => error,
            })
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.values.len() - self.index)
    }
}

/// Deserializer for a single query parameter value.
struct QueryValueDeserializer<'de> {
    value: &'de str,
    name: Option<&'de str>,
}

impl<'de> QueryValueDeserializer<'de> {
    fn new(value: &'de str, name: Option<&'de str>) -> Self {
        Self { value, name }
    }

    fn field_name(&self) -> String {
        self.name.unwrap_or("value").to_string()
    }
}

impl<'de> Deserializer<'de> for QueryValueDeserializer<'de> {
    type Error = QueryExtractError;

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let value =
            self.value
                .parse::<i128>()
                .map_err(|error| QueryExtractError::InvalidValue {
                    name: self.field_name(),
                    value: self.value.to_owned(),
                    expected: "i128",
                    message: error.to_string(),
                })?;
        visitor.visit_i128(value)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        let value =
            self.value
                .parse::<u128>()
                .map_err(|error| QueryExtractError::InvalidValue {
                    name: self.field_name(),
                    value: self.value.to_owned(),
                    expected: "u128",
                    message: error.to_string(),
                })?;
        visitor.visit_u128(value)
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(self.value)
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let b = parse_bool(self.value).map_err(|msg| QueryExtractError::InvalidValue {
            name: self.field_name(),
            value: self.value.to_string(),
            expected: "bool",
            message: msg,
        })?;
        visitor.visit_bool(b)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i8>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "i8",
                message: e.to_string(),
            })?;
        visitor.visit_i8(n)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i16>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "i16",
                message: e.to_string(),
            })?;
        visitor.visit_i16(n)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "i32",
                message: e.to_string(),
            })?;
        visitor.visit_i32(n)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<i64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "i64",
                message: e.to_string(),
            })?;
        visitor.visit_i64(n)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u8>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "u8",
                message: e.to_string(),
            })?;
        visitor.visit_u8(n)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u16>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "u16",
                message: e.to_string(),
            })?;
        visitor.visit_u16(n)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "u32",
                message: e.to_string(),
            })?;
        visitor.visit_u32(n)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<u64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "u64",
                message: e.to_string(),
            })?;
        visitor.visit_u64(n)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<f32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "f32",
                message: e.to_string(),
            })?;
        visitor.visit_f32(n)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let n = self
            .value
            .parse::<f64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "f64",
                message: e.to_string(),
            })?;
        visitor.visit_f64(n)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let mut chars = self.value.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => visitor.visit_char(c),
            _ => Err(QueryExtractError::InvalidValue {
                name: self.field_name(),
                value: self.value.to_string(),
                expected: "char",
                message: "expected single character".to_string(),
            }),
        }
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(self.value)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_string(self.value.to_owned())
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_bytes(self.value.as_bytes())
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_byte_buf(self.value.as_bytes().to_vec())
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.value.is_empty() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Single value as sequence of one
        visitor.visit_seq(QuerySeqAccess::with_name(vec![self.value], self.name))
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        QuerySeqAccess::with_name(vec![self.value], self.name).visit_tuple(len, visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // Can't deserialize a single value as a map
        Err(QueryExtractError::DeserializeError {
            message: "cannot deserialize single value as map".to_string(),
        })
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_enum(self.value.into_deserializer())
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str(self.value)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

/// Deserializer for a query field that may have multiple values.
///
/// This handles the Vec<T> case: ?tags=a&tags=b -> tags: ["a", "b"]
struct QueryFieldDeserializer<'de> {
    name: &'de str,
    values: Vec<&'de str>,
    form: Option<FormFieldKind>,
}

/// Bracketed form keys retain their array shape when deserializing an untyped value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FormFieldKind {
    Plain,
    Bracketed,
}

impl<'de> QueryFieldDeserializer<'de> {
    fn new(name: &'de str, values: Vec<&'de str>) -> Self {
        Self {
            name,
            values,
            form: None,
        }
    }

    fn scalar(&self) -> Option<&&'de str> {
        if self.form.is_some() {
            self.values.last()
        } else {
            self.values.first()
        }
    }

    fn scalar_deserializer(&self) -> Result<QueryValueDeserializer<'de>, QueryExtractError> {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_owned(),
            })?;
        Ok(QueryValueDeserializer::new(value, Some(self.name)))
    }
}

impl<'de> IntoDeserializer<'de, QueryExtractError> for QueryFieldDeserializer<'de> {
    type Deserializer = Self;

    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de> Deserializer<'de> for QueryFieldDeserializer<'de> {
    type Error = QueryExtractError;

    fn deserialize_i128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.scalar_deserializer()?.deserialize_i128(visitor)
    }

    fn deserialize_u128<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.scalar_deserializer()?.deserialize_u128(visitor)
    }

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.form == Some(FormFieldKind::Bracketed) {
            return self.deserialize_seq(visitor);
        }
        if let Some(value) = self.scalar() {
            visitor.visit_str(value)
        } else {
            visitor.visit_none()
        }
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let b = parse_bool(value).map_err(|msg| QueryExtractError::InvalidValue {
            name: self.name.to_string(),
            value: (*value).to_string(),
            expected: "bool",
            message: msg,
        })?;
        visitor.visit_bool(b)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<i8>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "i8",
                message: e.to_string(),
            })?;
        visitor.visit_i8(n)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<i16>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "i16",
                message: e.to_string(),
            })?;
        visitor.visit_i16(n)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<i32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "i32",
                message: e.to_string(),
            })?;
        visitor.visit_i32(n)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<i64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "i64",
                message: e.to_string(),
            })?;
        visitor.visit_i64(n)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<u8>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "u8",
                message: e.to_string(),
            })?;
        visitor.visit_u8(n)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<u16>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "u16",
                message: e.to_string(),
            })?;
        visitor.visit_u16(n)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<u32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "u32",
                message: e.to_string(),
            })?;
        visitor.visit_u32(n)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<u64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "u64",
                message: e.to_string(),
            })?;
        visitor.visit_u64(n)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<f32>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "f32",
                message: e.to_string(),
            })?;
        visitor.visit_f32(n)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let n = value
            .parse::<f64>()
            .map_err(|e| QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "f64",
                message: e.to_string(),
            })?;
        visitor.visit_f64(n)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        let mut chars = value.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => visitor.visit_char(c),
            _ => Err(QueryExtractError::InvalidValue {
                name: self.name.to_string(),
                value: (*value).to_string(),
                expected: "char",
                message: "expected single character".to_string(),
            }),
        }
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        visitor.visit_str(value)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        visitor.visit_string((*value).to_owned())
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        visitor.visit_bytes(value.as_bytes())
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        visitor.visit_byte_buf(value.as_bytes().to_vec())
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        if self.values.is_empty() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_unit_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // This is the Vec<T> case: return all values as a sequence
        visitor.visit_seq(QuerySeqAccess::with_name(self.values, Some(self.name)))
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        QuerySeqAccess::with_name(self.values, Some(self.name)).visit_tuple(len, visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V>(self, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(QueryExtractError::DeserializeError {
            message: "cannot deserialize query field as map".to_string(),
        })
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        visitor.visit_enum((*value).into_deserializer())
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let value = self
            .scalar()
            .ok_or_else(|| QueryExtractError::MissingParam {
                name: self.name.to_string(),
            })?;
        visitor.visit_str(value)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

// ============================================================================
// Application State Extractor
// ============================================================================

/// Application state container.
///
/// `AppState` holds typed state values that can be shared across request handlers.
/// State is typically set up when creating the application and injected into
/// requests by the router/server.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::extract::{AppState, State};
/// use std::sync::Arc;
///
/// // Define your state types
/// struct DatabasePool { /* ... */ }
/// struct Config { api_key: String }
///
/// // Build the app state
/// let state = AppState::new()
///     .with(Arc::new(DatabasePool::new()))
///     .with(Arc::new(Config { api_key: "secret".into() }));
///
/// // In handlers, extract the state
/// async fn handler(db: State<Arc<DatabasePool>>, config: State<Arc<Config>>) {
///     // Use db and config...
/// }
/// ```
#[derive(Debug, Default, Clone)]
pub struct AppState {
    inner: std::sync::Arc<crate::app::StateContainer>,
}

impl AppState {
    /// Create an empty application state container.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: std::sync::Arc::new(crate::app::StateContainer::new()),
        }
    }

    /// Add a typed state value.
    ///
    /// The value must be `Send + Sync + 'static` to be safely shared across
    /// requests and threads.
    #[must_use]
    pub fn with<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        std::sync::Arc::make_mut(&mut self.inner).insert(value);
        self
    }

    pub(crate) fn from_container(inner: std::sync::Arc<crate::app::StateContainer>) -> Self {
        Self { inner }
    }

    /// Get a reference to a typed state value.
    #[must_use]
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner.get_ref::<T>()
    }

    /// Check if state contains a value of type T.
    #[must_use]
    pub fn contains<T: Send + Sync + 'static>(&self) -> bool {
        self.inner.contains::<T>()
    }

    /// Return the number of state values.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns true if no state values are stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

/// State extractor for application-wide shared state.
///
/// Extracts a typed state value from the application state stored in request
/// extensions. The state must have been previously registered with the application.
///
/// # Type Requirements
///
/// The type `T` must be `Clone + Send + Sync + 'static`.
///
/// # Error Responses
///
/// - **500 Internal Server Error**: State type not found (server configuration error)
///
/// # Example
///
/// ```ignore
/// use fastapi_core::extract::State;
/// use std::sync::Arc;
///
/// struct DatabasePool { /* ... */ }
///
/// #[get("/users")]
/// async fn list_users(db: State<Arc<DatabasePool>>) -> impl IntoResponse {
///     // db.0 contains the Arc<DatabasePool>
///     let users = db.query_users().await;
///     Json(users)
/// }
/// ```
#[derive(Debug, Clone)]
pub struct State<T>(pub T);

impl<T> State<T> {
    /// Unwrap the inner value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for State<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for State<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Error returned when state extraction fails.
#[derive(Debug)]
pub enum StateExtractError {
    /// Application state not found in request extensions.
    ///
    /// This indicates the server was not configured to inject state into requests.
    MissingAppState,
    /// Requested state type not found.
    ///
    /// The type was not registered with the application state.
    MissingStateType {
        /// The name of the type that was not found.
        type_name: &'static str,
    },
}

impl std::fmt::Display for StateExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingAppState => {
                write!(f, "Application state not configured in request")
            }
            Self::MissingStateType { type_name } => {
                write!(f, "State type not found: {type_name}")
            }
        }
    }
}

impl std::error::Error for StateExtractError {}

impl IntoResponse for StateExtractError {
    fn into_response(self) -> crate::response::Response {
        // State extraction failures are server configuration errors (500)
        HttpError::internal()
            .with_detail(self.to_string())
            .into_response()
    }
}

impl<T> FromRequest for State<T>
where
    T: Clone + Send + Sync + 'static,
{
    type Error = StateExtractError;

    fn is_missing(error: &Self::Error) -> bool {
        matches!(
            error,
            StateExtractError::MissingAppState | StateExtractError::MissingStateType { .. }
        )
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        // Get the AppState from request extensions
        let app_state = req
            .get_extension::<AppState>()
            .ok_or(StateExtractError::MissingAppState)?;

        // Get the specific state type
        let value = app_state
            .get::<T>()
            .ok_or(StateExtractError::MissingStateType {
                type_name: std::any::type_name::<T>(),
            })?;

        Ok(State(value.clone()))
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;
    use crate::request::Method;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    #[derive(Clone, Debug, PartialEq)]
    struct DatabasePool {
        connection_string: String,
    }

    #[derive(Clone, Debug, PartialEq)]
    struct AppConfig {
        debug: bool,
        port: u16,
    }

    #[test]
    fn app_state_new_is_empty() {
        let state = AppState::new();
        assert!(state.is_empty());
        assert_eq!(state.len(), 0);
    }

    #[test]
    fn app_state_with_single_type() {
        let db = DatabasePool {
            connection_string: "postgres://localhost".into(),
        };
        let state = AppState::new().with(db.clone());

        assert!(!state.is_empty());
        assert_eq!(state.len(), 1);
        assert!(state.contains::<DatabasePool>());
        assert_eq!(state.get::<DatabasePool>(), Some(&db));
    }

    #[test]
    fn app_state_with_multiple_types() {
        let db = DatabasePool {
            connection_string: "postgres://localhost".into(),
        };
        let config = AppConfig {
            debug: true,
            port: 8080,
        };

        let state = AppState::new().with(db.clone()).with(config.clone());

        assert_eq!(state.len(), 2);
        assert_eq!(state.get::<DatabasePool>(), Some(&db));
        assert_eq!(state.get::<AppConfig>(), Some(&config));
    }

    #[test]
    fn app_state_get_missing_type() {
        let state = AppState::new().with(42i32);
        assert!(state.get::<String>().is_none());
        assert!(!state.contains::<String>());
    }

    #[test]
    fn state_deref() {
        let state = State(42i32);
        assert_eq!(*state, 42);
    }

    #[test]
    fn state_into_inner() {
        let state = State("hello".to_string());
        assert_eq!(state.into_inner(), "hello");
    }

    #[test]
    fn state_extract_success() {
        let ctx = test_context();
        let db = DatabasePool {
            connection_string: "postgres://localhost".into(),
        };
        let app_state = AppState::new().with(db.clone());

        let mut req = Request::new(Method::Get, "/test");
        req.insert_extension(app_state);

        let result =
            futures_executor::block_on(State::<DatabasePool>::from_request(&ctx, &mut req));
        let State(extracted) = result.unwrap();
        assert_eq!(extracted, db);
    }

    #[test]
    fn state_extract_multiple_types() {
        let ctx = test_context();
        let db = DatabasePool {
            connection_string: "postgres://localhost".into(),
        };
        let config = AppConfig {
            debug: true,
            port: 8080,
        };
        let app_state = AppState::new().with(db.clone()).with(config.clone());

        let mut req = Request::new(Method::Get, "/test");
        req.insert_extension(app_state);

        // Extract DatabasePool
        let result =
            futures_executor::block_on(State::<DatabasePool>::from_request(&ctx, &mut req));
        let State(extracted_db) = result.unwrap();
        assert_eq!(extracted_db, db);

        // Extract AppConfig
        let result = futures_executor::block_on(State::<AppConfig>::from_request(&ctx, &mut req));
        let State(extracted_config) = result.unwrap();
        assert_eq!(extracted_config, config);
    }

    #[test]
    fn state_extract_missing_app_state() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        // Don't insert AppState

        let result =
            futures_executor::block_on(State::<DatabasePool>::from_request(&ctx, &mut req));
        assert!(matches!(result, Err(StateExtractError::MissingAppState)));
    }

    #[test]
    fn state_extract_missing_type() {
        let ctx = test_context();
        let app_state = AppState::new().with(42i32);

        let mut req = Request::new(Method::Get, "/test");
        req.insert_extension(app_state);

        let result =
            futures_executor::block_on(State::<DatabasePool>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(StateExtractError::MissingStateType { .. })
        ));
    }

    #[test]
    fn state_error_display() {
        let err = StateExtractError::MissingAppState;
        assert!(err.to_string().contains("not configured"));

        let err = StateExtractError::MissingStateType {
            type_name: "DatabasePool",
        };
        assert!(err.to_string().contains("DatabasePool"));
    }

    #[test]
    fn app_state_clone() {
        let db = DatabasePool {
            connection_string: "postgres://localhost".into(),
        };
        let state1 = AppState::new().with(db.clone());
        let state2 = state1.clone();

        assert_eq!(state2.get::<DatabasePool>(), Some(&db));
    }

    #[test]
    fn state_with_arc() {
        use std::sync::Arc;

        let ctx = test_context();
        let db = Arc::new(DatabasePool {
            connection_string: "postgres://localhost".into(),
        });
        let app_state = AppState::new().with(db.clone());

        let mut req = Request::new(Method::Get, "/test");
        req.insert_extension(app_state);

        let result =
            futures_executor::block_on(State::<Arc<DatabasePool>>::from_request(&ctx, &mut req));
        let State(extracted) = result.unwrap();
        assert_eq!(extracted.connection_string, "postgres://localhost");
    }
}

// ============================================================================
// Header Extractor
// ============================================================================

/// A value paired with its HTTP header name.
///
/// Use [`NamedHeader<T, N>`] to extract a request header whose name is supplied
/// by a [`HeaderName`] marker. Required named headers return a 422 validation
/// response when missing or invalid; `Option<NamedHeader<T, N>>` yields `None`
/// only when the header is missing. Invalid supplied values still return 422.
///
/// # Example
///
/// ```
/// use fastapi_core::Header;
///
/// let request_id = Header::new("X-Request-Id", String::from("request-42"));
/// assert_eq!(request_id.name, "X-Request-Id");
/// assert_eq!(request_id.value, "request-42");
/// assert_eq!(request_id.into_inner(), "request-42");
/// ```
#[derive(Debug, Clone)]
pub struct Header<T> {
    /// The extracted header value.
    pub value: T,
    /// The original header name used for extraction.
    pub name: String,
}

impl<T> Header<T> {
    /// Create a new Header wrapper.
    #[must_use]
    pub fn new(name: impl Into<String>, value: T) -> Self {
        Self {
            value,
            name: name.into(),
        }
    }

    /// Unwrap the inner value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> Deref for Header<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> DerefMut for Header<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

/// Convert a snake_case name to Header-Case.
///
/// Examples:
/// - `x_request_id` -> `X-Request-Id`
/// - `content_type` -> `Content-Type`
/// - `authorization` -> `Authorization`
#[must_use]
pub fn snake_to_header_case(name: &str) -> String {
    name.split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => {
                    let mut result = first.to_uppercase().to_string();
                    result.extend(chars);
                    result
                }
            }
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// Error returned when header extraction fails.
#[derive(Debug)]
pub enum HeaderExtractError {
    /// Required header is missing from the request.
    MissingHeader {
        /// The header name that was expected.
        name: String,
    },
    /// Header value could not be parsed as UTF-8.
    InvalidUtf8 {
        /// The header name.
        name: String,
    },
    /// Header value could not be parsed to the target type.
    ParseError {
        /// The header name.
        name: String,
        /// The raw value that couldn't be parsed.
        value: String,
        /// Description of the expected type.
        expected: &'static str,
        /// The parse error message.
        message: String,
    },
}

impl std::fmt::Display for HeaderExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingHeader { name } => {
                write!(f, "Missing required header: {name}")
            }
            Self::InvalidUtf8 { name } => {
                write!(f, "Header '{name}' contains invalid UTF-8")
            }
            Self::ParseError {
                name,
                value,
                expected,
                message,
            } => {
                write!(
                    f,
                    "Failed to parse header '{name}' value '{value}' as {expected}: {message}"
                )
            }
        }
    }
}

impl std::error::Error for HeaderExtractError {}

impl HeaderExtractError {
    fn validation_errors(self) -> ValidationErrors {
        // Missing or invalid headers produce a 422 validation response.
        let error = match &self {
            HeaderExtractError::MissingHeader { name } => {
                ValidationError::missing(crate::error::loc::header(name))
                    .with_msg(format!("Missing required header: {name}"))
            }
            HeaderExtractError::InvalidUtf8 { name } => {
                ValidationError::type_error(crate::error::loc::header(name), "string")
                    .with_msg(format!("Header '{name}' contains invalid UTF-8"))
            }
            HeaderExtractError::ParseError {
                name,
                value,
                expected,
                message,
            } => ValidationError::type_error(crate::error::loc::header(name), expected)
                .with_msg(format!("Failed to parse as {expected}: {message}"))
                .with_input(serde_json::Value::String(value.clone())),
        };
        ValidationErrors::single(error)
    }
}

impl IntoResponse for HeaderExtractError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        Ok(self.validation_errors())
    }

    fn into_response(self) -> crate::response::Response {
        self.validation_errors().into_response()
    }
}

/// Trait for types that can be extracted from header values.
pub trait FromHeaderValue: Sized {
    /// Parse the header value.
    fn from_header_value(value: &str) -> Result<Self, String>;

    /// Return the expected type name for error messages.
    fn type_name() -> &'static str;
}

impl FromHeaderValue for String {
    fn from_header_value(value: &str) -> Result<Self, String> {
        Ok(value.to_string())
    }

    fn type_name() -> &'static str {
        "String"
    }
}

impl FromHeaderValue for i32 {
    fn from_header_value(value: &str) -> Result<Self, String> {
        value.parse().map_err(|e| format!("{e}"))
    }

    fn type_name() -> &'static str {
        "i32"
    }
}

impl FromHeaderValue for i64 {
    fn from_header_value(value: &str) -> Result<Self, String> {
        value.parse().map_err(|e| format!("{e}"))
    }

    fn type_name() -> &'static str {
        "i64"
    }
}

impl FromHeaderValue for u32 {
    fn from_header_value(value: &str) -> Result<Self, String> {
        value.parse().map_err(|e| format!("{e}"))
    }

    fn type_name() -> &'static str {
        "u32"
    }
}

impl FromHeaderValue for u64 {
    fn from_header_value(value: &str) -> Result<Self, String> {
        value.parse().map_err(|e| format!("{e}"))
    }

    fn type_name() -> &'static str {
        "u64"
    }
}

impl FromHeaderValue for bool {
    fn from_header_value(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Ok(true),
            "false" | "0" | "no" | "off" => Ok(false),
            _ => Err(format!("invalid boolean: {value}")),
        }
    }

    fn type_name() -> &'static str {
        "bool"
    }
}

/// Named header extractor with explicit header name.
///
/// Use this when the header name doesn't match a type name.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::extract::NamedHeader;
///
/// async fn handler(
///     auth: NamedHeader<String, AuthorizationHeader>,
///     trace: NamedHeader<String, XRequestIdHeader>,
/// ) -> impl IntoResponse {
///     // ...
/// }
///
/// struct AuthorizationHeader;
/// impl HeaderName for AuthorizationHeader {
///     const NAME: &'static str = "Authorization";
/// }
/// ```
#[derive(Debug, Clone)]
pub struct NamedHeader<T, N> {
    /// The extracted header value.
    pub value: T,
    _marker: std::marker::PhantomData<N>,
}

/// Trait for header name markers.
pub trait HeaderName {
    /// The HTTP header name.
    const NAME: &'static str;
}

impl<T, N> NamedHeader<T, N> {
    /// Create a new named header wrapper.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            value,
            _marker: std::marker::PhantomData,
        }
    }

    /// Unwrap the inner value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T, N> Deref for NamedHeader<T, N> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T, N> DerefMut for NamedHeader<T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<T, N> FromRequest for NamedHeader<T, N>
where
    T: FromHeaderValue + Send + Sync + 'static,
    N: HeaderName + Send + Sync + 'static,
{
    type Error = HeaderExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn is_missing(error: &Self::Error) -> bool {
        matches!(error, HeaderExtractError::MissingHeader { .. })
    }

    fn validation_location() -> Vec<crate::error::LocItem> {
        vec![
            crate::error::LocItem::field("header"),
            crate::error::LocItem::field(N::NAME),
        ]
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let header_name = N::NAME;

        let value_bytes =
            req.headers()
                .get(header_name)
                .ok_or_else(|| HeaderExtractError::MissingHeader {
                    name: header_name.to_string(),
                })?;

        let value_str =
            std::str::from_utf8(value_bytes).map_err(|_| HeaderExtractError::InvalidUtf8 {
                name: header_name.to_string(),
            })?;

        let value =
            T::from_header_value(value_str).map_err(|message| HeaderExtractError::ParseError {
                name: header_name.to_string(),
                value: value_str.to_string(),
                expected: T::type_name(),
                message,
            })?;

        Ok(NamedHeader::new(value))
    }
}

// Common header name markers
/// Authorization header marker.
pub struct Authorization;
impl HeaderName for Authorization {
    const NAME: &'static str = "authorization";
}

/// Content-Type header marker.
pub struct ContentType;
impl HeaderName for ContentType {
    const NAME: &'static str = "content-type";
}

/// Accept header marker.
pub struct Accept;
impl HeaderName for Accept {
    const NAME: &'static str = "accept";
}

/// X-Request-Id header marker.
pub struct XRequestId;
impl HeaderName for XRequestId {
    const NAME: &'static str = "x-request-id";
}

/// User-Agent header marker.
pub struct UserAgent;
impl HeaderName for UserAgent {
    const NAME: &'static str = "user-agent";
}

/// Host header marker.
pub struct Host;
impl HeaderName for Host {
    const NAME: &'static str = "host";
}

// ============================================================================
// OAuth2 Security Extractors
// ============================================================================

/// OAuth2 password bearer security scheme extractor.
///
/// Extracts a bearer token from the `Authorization` header. This implements
/// the OAuth2 password bearer flow where the client sends a token in the
/// format `Bearer <token>`.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::OAuth2PasswordBearer;
///
/// async fn protected_route(token: OAuth2PasswordBearer) -> impl IntoResponse {
///     // Validate the token and get user
///     let user = validate_token(&token.token).await?;
///     format!("Hello, {}!", user.name)
/// }
/// ```
///
/// # Auto-Error Behavior
///
/// When `auto_error` is `true` (default), missing or invalid tokens result
/// in a 401 Unauthorized response with a `WWW-Authenticate: Bearer` header.
///
/// When `auto_error` is `false`, use `Option<OAuth2PasswordBearer>` to handle
/// missing tokens in your handler logic.
///
/// # OpenAPI
///
/// This extractor generates the following OpenAPI security scheme:
/// ```yaml
/// securitySchemes:
///   OAuth2PasswordBearer:
///     type: oauth2
///     flows:
///       password:
///         tokenUrl: "/token"
///         scopes: {}
/// ```
#[derive(Debug, Clone)]
pub struct OAuth2PasswordBearer {
    /// The extracted bearer token (without the "Bearer " prefix).
    pub token: String,
}

impl OAuth2PasswordBearer {
    /// Create a new OAuth2PasswordBearer with the given token.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
        }
    }

    /// Get the token value.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Consume self and return the token.
    #[must_use]
    pub fn into_token(self) -> String {
        self.token
    }
}

impl Deref for OAuth2PasswordBearer {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.token
    }
}

/// Configuration for OAuth2PasswordBearer extraction.
///
/// Use this to customize the token extraction behavior.
#[derive(Debug, Clone)]
pub struct OAuth2PasswordBearerConfig {
    /// URL to obtain the token. Required for OpenAPI documentation.
    pub token_url: String,
    /// URL to refresh the token. Optional.
    pub refresh_url: Option<String>,
    /// OAuth2 scopes with their descriptions.
    pub scopes: std::collections::HashMap<String, String>,
    /// Custom scheme name for OpenAPI documentation.
    pub scheme_name: Option<String>,
    /// Description for OpenAPI documentation.
    pub description: Option<String>,
    /// Whether to automatically return 401 on missing/invalid token.
    /// Default: true.
    pub auto_error: bool,
}

impl Default for OAuth2PasswordBearerConfig {
    fn default() -> Self {
        Self {
            token_url: "/token".to_string(),
            refresh_url: None,
            scopes: std::collections::HashMap::new(),
            scheme_name: None,
            description: None,
            auto_error: true,
        }
    }
}

impl OAuth2PasswordBearerConfig {
    fn metadata(&self) -> fastapi_openapi::SecurityMetadata {
        use fastapi_openapi::{OAuthFlows, OAuthPasswordFlow, SecurityMetadata, SecurityScheme};

        SecurityMetadata::new(
            self.scheme_name
                .as_deref()
                .unwrap_or("OAuth2PasswordBearer"),
            SecurityScheme::OAuth2 {
                flows: Box::new(OAuthFlows {
                    password: Some(OAuthPasswordFlow {
                        token_url: self.token_url.clone(),
                        refresh_url: self.refresh_url.clone(),
                        scopes: self.scopes.clone(),
                    }),
                    ..OAuthFlows::default()
                }),
                description: self.description.clone(),
            },
        )
    }

    /// Create a new configuration with the given token URL.
    #[must_use]
    pub fn new(token_url: impl Into<String>) -> Self {
        Self {
            token_url: token_url.into(),
            ..Default::default()
        }
    }

    /// Set the refresh URL.
    #[must_use]
    pub fn with_refresh_url(mut self, url: impl Into<String>) -> Self {
        self.refresh_url = Some(url.into());
        self
    }

    /// Add an OAuth2 scope.
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>, description: impl Into<String>) -> Self {
        self.scopes.insert(scope.into(), description.into());
        self
    }

    /// Set the scheme name for OpenAPI.
    #[must_use]
    pub fn with_scheme_name(mut self, name: impl Into<String>) -> Self {
        self.scheme_name = Some(name.into());
        self
    }

    /// Set the description for OpenAPI.
    #[must_use]
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set whether to auto-error on missing/invalid tokens.
    #[must_use]
    pub fn with_auto_error(mut self, auto_error: bool) -> Self {
        self.auto_error = auto_error;
        self
    }
}

/// Error when OAuth2 bearer token extraction fails.
#[derive(Debug, Clone)]
pub struct OAuth2BearerError {
    /// The kind of error that occurred.
    pub kind: OAuth2BearerErrorKind,
}

/// The specific kind of OAuth2 bearer error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuth2BearerErrorKind {
    /// Authorization header is missing.
    MissingHeader,
    /// More than one Authorization field was supplied.
    DuplicateHeader,
    /// Authorization header doesn't start with "Bearer ".
    InvalidScheme,
    /// Token is empty after "Bearer " prefix.
    EmptyToken,
    /// The complete credential does not follow the Bearer token grammar.
    InvalidFormat,
}

impl OAuth2BearerError {
    /// Create an ambiguous credentials error.
    #[must_use]
    pub fn duplicate_header() -> Self {
        Self {
            kind: OAuth2BearerErrorKind::DuplicateHeader,
        }
    }

    /// Create a new missing header error.
    #[must_use]
    pub fn missing_header() -> Self {
        Self {
            kind: OAuth2BearerErrorKind::MissingHeader,
        }
    }

    /// Create a new invalid scheme error.
    #[must_use]
    pub fn invalid_scheme() -> Self {
        Self {
            kind: OAuth2BearerErrorKind::InvalidScheme,
        }
    }

    /// Create a new empty token error.
    #[must_use]
    pub fn empty_token() -> Self {
        Self {
            kind: OAuth2BearerErrorKind::EmptyToken,
        }
    }

    /// Create a malformed credential error.
    #[must_use]
    pub fn invalid_format() -> Self {
        Self {
            kind: OAuth2BearerErrorKind::InvalidFormat,
        }
    }
}

impl fmt::Display for OAuth2BearerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            OAuth2BearerErrorKind::MissingHeader => {
                write!(f, "Missing Authorization header")
            }
            OAuth2BearerErrorKind::DuplicateHeader => {
                write!(f, "Multiple Authorization headers are not allowed")
            }
            OAuth2BearerErrorKind::InvalidScheme => {
                write!(f, "Authorization header must use Bearer scheme")
            }
            OAuth2BearerErrorKind::EmptyToken => {
                write!(f, "Bearer token is empty")
            }
            OAuth2BearerErrorKind::InvalidFormat => {
                write!(f, "Invalid format in Bearer credentials")
            }
        }
    }
}

impl IntoResponse for OAuth2BearerError {
    fn into_response(self) -> crate::response::Response {
        use crate::response::{Response, ResponseBody, StatusCode};

        let message = match self.kind {
            OAuth2BearerErrorKind::MissingHeader => "Not authenticated",
            OAuth2BearerErrorKind::DuplicateHeader => {
                "Multiple Authorization headers are not allowed"
            }
            OAuth2BearerErrorKind::InvalidScheme => "Invalid authentication credentials",
            OAuth2BearerErrorKind::EmptyToken => "Invalid authentication credentials",
            OAuth2BearerErrorKind::InvalidFormat => "Invalid authentication credentials",
        };

        let body = serde_json::json!({
            "detail": message
        });

        let duplicate = self.kind == OAuth2BearerErrorKind::DuplicateHeader;
        let response = Response::with_status(if duplicate {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNAUTHORIZED
        })
        .header("content-type", b"application/json".to_vec())
        .body(ResponseBody::Bytes(body.to_string().into_bytes()));
        if duplicate {
            response
        } else {
            response.header("www-authenticate", b"Bearer".to_vec())
        }
    }
}

impl FromRequest for OAuth2PasswordBearer {
    type Error = OAuth2BearerError;

    fn is_missing(error: &Self::Error) -> bool {
        error.kind == OAuth2BearerErrorKind::MissingHeader
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        if has_other_authorization_scheme(req, "Bearer") {
            return Ok(None);
        }
        extract_optional::<Self>(ctx, req).await
    }

    fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
        Some(OAuth2PasswordBearerConfig::default().metadata())
    }

    fn security_metadata_with_state(
        state: &crate::app::StateContainer,
    ) -> Option<fastapi_openapi::SecurityMetadata> {
        state
            .get_ref::<OAuth2PasswordBearerConfig>()
            .map(OAuth2PasswordBearerConfig::metadata)
            .or_else(Self::security_metadata)
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let auth_header = authorization_header(req)
            .map_err(|_| OAuth2BearerError::duplicate_header())?
            .ok_or_else(OAuth2BearerError::missing_header)?;

        let auth_str =
            std::str::from_utf8(auth_header).map_err(|_| OAuth2BearerError::invalid_scheme())?;

        let token = token_credential(auth_str, "Bearer").map_err(|error| match error {
            TokenCredentialError::InvalidScheme => OAuth2BearerError::invalid_scheme(),
            TokenCredentialError::Empty => OAuth2BearerError::empty_token(),
            TokenCredentialError::InvalidFormat => OAuth2BearerError::invalid_format(),
        })?;

        // Reject excessively long tokens to prevent memory/DoS issues
        const MAX_TOKEN_LEN: usize = 8192;
        if token.len() > MAX_TOKEN_LEN {
            return Err(OAuth2BearerError::empty_token());
        }

        Ok(OAuth2PasswordBearer::new(token))
    }
}

/// Bearer credential for an OAuth2 authorization-code security scheme.
///
/// Extraction has the same behavior as [`OAuth2PasswordBearer`]. Register an
/// [`OAuth2AuthorizationCodeBearerConfig`] in application state to publish the
/// provider's authorization and token URLs in OpenAPI. No endpoints are created;
/// applications remain responsible for token validation and permission checks.
/// Use `Option<OAuth2AuthorizationCodeBearer>` for optional authentication.
#[derive(Clone)]
pub struct OAuth2AuthorizationCodeBearer {
    /// The bearer token without its scheme prefix.
    pub token: String,
}

impl OAuth2AuthorizationCodeBearer {
    /// Wrap an extracted credential without validating its authenticity.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
        }
    }

    /// Borrow the token.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Consume the credential and return its token.
    #[must_use]
    pub fn into_token(self) -> String {
        self.token
    }
}

impl fmt::Debug for OAuth2AuthorizationCodeBearer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2AuthorizationCodeBearer")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

impl Deref for OAuth2AuthorizationCodeBearer {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.token
    }
}

/// OpenAPI configuration for [`OAuth2AuthorizationCodeBearer`].
///
/// Both endpoint URLs must be supplied explicitly. Register this value using
/// `App::builder().state(config)` when OpenAPI is enabled. Required versus
/// optional authentication is expressed by the handler's extractor type, not by
/// this documentation configuration.
#[derive(Debug, Clone)]
pub struct OAuth2AuthorizationCodeBearerConfig {
    /// Provider's authorization endpoint.
    pub authorization_url: String,
    /// Provider's token endpoint.
    pub token_url: String,
    /// Optional refresh endpoint.
    pub refresh_url: Option<String>,
    /// Available scopes with their descriptions.
    pub scopes: std::collections::HashMap<String, String>,
    /// Component name; defaults to `OAuth2AuthorizationCodeBearer`.
    pub scheme_name: Option<String>,
    /// Description of the security scheme.
    pub description: Option<String>,
}

impl OAuth2AuthorizationCodeBearerConfig {
    /// Configure the provider's authorization and token endpoints.
    #[must_use]
    pub fn new(authorization_url: impl Into<String>, token_url: impl Into<String>) -> Self {
        Self {
            authorization_url: authorization_url.into(),
            token_url: token_url.into(),
            refresh_url: None,
            scopes: std::collections::HashMap::new(),
            scheme_name: None,
            description: None,
        }
    }

    /// Set the refresh endpoint URL.
    #[must_use]
    pub fn with_refresh_url(mut self, url: impl Into<String>) -> Self {
        self.refresh_url = Some(url.into());
        self
    }

    /// Describe an available scope without requiring it on any operation.
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>, description: impl Into<String>) -> Self {
        self.scopes.insert(scope.into(), description.into());
        self
    }

    /// Set the security component name.
    #[must_use]
    pub fn with_scheme_name(mut self, name: impl Into<String>) -> Self {
        self.scheme_name = Some(name.into());
        self
    }

    /// Set the security scheme's description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    fn metadata(&self) -> fastapi_openapi::SecurityMetadata {
        use fastapi_openapi::{
            OAuthAuthorizationCodeFlow, OAuthFlows, SecurityMetadata, SecurityScheme,
        };

        SecurityMetadata::new(
            self.scheme_name
                .as_deref()
                .unwrap_or("OAuth2AuthorizationCodeBearer"),
            SecurityScheme::OAuth2 {
                flows: Box::new(OAuthFlows {
                    authorization_code: Some(OAuthAuthorizationCodeFlow {
                        authorization_url: self.authorization_url.clone(),
                        token_url: self.token_url.clone(),
                        refresh_url: self.refresh_url.clone(),
                        scopes: self.scopes.clone(),
                    }),
                    ..OAuthFlows::default()
                }),
                description: self.description.clone(),
            },
        )
    }
}

impl FromRequest for OAuth2AuthorizationCodeBearer {
    type Error = OAuth2BearerError;

    fn is_missing(error: &Self::Error) -> bool {
        OAuth2PasswordBearer::is_missing(error)
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        OAuth2PasswordBearer::from_request_optional(ctx, req)
            .await
            .map(|credential| credential.map(|credential| Self::new(credential.into_token())))
    }

    fn security_metadata_with_state(
        state: &crate::app::StateContainer,
    ) -> Option<fastapi_openapi::SecurityMetadata> {
        let config = state
            .get_ref::<OAuth2AuthorizationCodeBearerConfig>()
            .expect("OAuth2AuthorizationCodeBearer requires explicit OpenAPI endpoints: register .state(OAuth2AuthorizationCodeBearerConfig::new(authorization_url, token_url))");
        Some(config.metadata())
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        OAuth2PasswordBearer::from_request(ctx, req)
            .await
            .map(|credential| Self::new(credential.into_token()))
    }
}

/// Complete Authorization header associated with an OpenID Connect provider.
///
/// This follows FastAPI's `OpenIdConnect` contract: the header is returned
/// verbatim, including its authentication scheme. It is not restricted to
/// Bearer credentials. Applications must validate the credential, issuer and
/// required scopes. The discovery document is documented, not fetched.
///
/// Register [`OpenIdConnectConfig`] in application state when enabling OpenAPI.
/// `Option<OpenIdConnect>` accepts a missing header while preserving encoding
/// and size errors. Debug output redacts the complete credential.
#[derive(Clone)]
pub struct OpenIdConnect {
    /// Complete Authorization header, including the scheme.
    pub authorization: String,
}

impl OpenIdConnect {
    /// Wrap a complete Authorization header without authenticating it.
    #[must_use]
    pub fn new(authorization: impl Into<String>) -> Self {
        Self {
            authorization: authorization.into(),
        }
    }

    /// Borrow the complete Authorization header.
    #[must_use]
    pub fn authorization(&self) -> &str {
        &self.authorization
    }

    /// Consume the credential and return the complete Authorization header.
    #[must_use]
    pub fn into_authorization(self) -> String {
        self.authorization
    }
}

impl fmt::Debug for OpenIdConnect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenIdConnect")
            .field("authorization", &"[REDACTED]")
            .finish()
    }
}

impl Deref for OpenIdConnect {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.authorization
    }
}

/// Explicit provider metadata for [`OpenIdConnect`].
#[derive(Debug, Clone)]
pub struct OpenIdConnectConfig {
    /// URL of the provider's OpenID Connect discovery document.
    pub open_id_connect_url: String,
    /// Component name; defaults to `OpenIdConnect`.
    pub scheme_name: Option<String>,
    /// Description of the security scheme.
    pub description: Option<String>,
}

impl OpenIdConnectConfig {
    /// Describe the provider's discovery URL without fetching it.
    #[must_use]
    pub fn new(discovery_url: impl Into<String>) -> Self {
        Self {
            open_id_connect_url: discovery_url.into(),
            scheme_name: None,
            description: None,
        }
    }

    /// Set the security component name.
    #[must_use]
    pub fn with_scheme_name(mut self, name: impl Into<String>) -> Self {
        self.scheme_name = Some(name.into());
        self
    }

    /// Set the security scheme's description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    fn metadata(&self) -> fastapi_openapi::SecurityMetadata {
        fastapi_openapi::SecurityMetadata::new(
            self.scheme_name.as_deref().unwrap_or("OpenIdConnect"),
            fastapi_openapi::SecurityScheme::OpenIdConnect {
                open_id_connect_url: self.open_id_connect_url.clone(),
                description: self.description.clone(),
            },
        )
    }
}

/// Failure to extract an OpenID Connect Authorization header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenIdConnectError {
    /// No Authorization header was supplied.
    MissingHeader,
    /// More than one Authorization field was supplied.
    DuplicateHeader,
    /// The supplied header is empty.
    EmptyHeader,
    /// The supplied header is not valid UTF-8.
    InvalidUtf8,
    /// The supplied header exceeds the 8 KiB credential limit.
    HeaderTooLong,
}

impl fmt::Display for OpenIdConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingHeader => "Missing Authorization header",
            Self::DuplicateHeader => "Multiple Authorization headers are not allowed",
            Self::EmptyHeader => "Authorization header is empty",
            Self::InvalidUtf8 => "Authorization header is not valid UTF-8",
            Self::HeaderTooLong => "Authorization header exceeds 8 KiB",
        })
    }
}

impl IntoResponse for OpenIdConnectError {
    fn into_response(self) -> crate::response::Response {
        use crate::response::{Response, ResponseBody, StatusCode};

        let detail = match self {
            Self::MissingHeader => "Not authenticated",
            Self::DuplicateHeader => "Multiple Authorization headers are not allowed",
            _ => "Invalid authentication credentials",
        };
        let response = Response::with_status(if self == Self::DuplicateHeader {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNAUTHORIZED
        })
        .header("content-type", b"application/json".to_vec())
        .body(ResponseBody::Bytes(
            serde_json::json!({"detail": detail})
                .to_string()
                .into_bytes(),
        ));
        if self == Self::DuplicateHeader {
            response
        } else {
            response.header("www-authenticate", b"Bearer".to_vec())
        }
    }
}

impl FromRequest for OpenIdConnect {
    type Error = OpenIdConnectError;

    fn is_missing(error: &Self::Error) -> bool {
        *error == OpenIdConnectError::MissingHeader
    }

    fn security_metadata_with_state(
        state: &crate::app::StateContainer,
    ) -> Option<fastapi_openapi::SecurityMetadata> {
        let config = state
            .get_ref::<OpenIdConnectConfig>()
            .expect("OpenIdConnect requires an explicit OpenAPI discovery URL: register .state(OpenIdConnectConfig::new(discovery_url))");
        Some(config.metadata())
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let header = authorization_header(req)
            .map_err(|_| OpenIdConnectError::DuplicateHeader)?
            .ok_or(OpenIdConnectError::MissingHeader)?;
        if header.is_empty() {
            return Err(OpenIdConnectError::EmptyHeader);
        }
        if header.len() > 8192 {
            return Err(OpenIdConnectError::HeaderTooLong);
        }
        let authorization =
            std::str::from_utf8(header).map_err(|_| OpenIdConnectError::InvalidUtf8)?;
        Ok(Self::new(authorization))
    }
}

// ============================================================================
// OAuth2 Password Request Forms
// ============================================================================

/// Credentials submitted to an OAuth2 password token endpoint.
///
/// Extracts an `application/x-www-form-urlencoded` body with required
/// `username` and `password` fields. `grant_type` may be omitted, but when
/// supplied it must be exactly `password`. Use
/// [`OAuth2PasswordRequestFormStrict`] to require it.
///
/// The incoming `scope` string is split on whitespace into [`Self::scopes`].
/// Parsing uses [`Form`], including its body limits, decoding, repeated-field
/// handling, and error responses. This extracts credentials; the application
/// remains responsible for validating them and issuing a token.
///
/// `Debug` redacts the password and client secret.
pub struct OAuth2PasswordRequestForm {
    /// The submitted grant type, if present; always `password` after extraction.
    pub grant_type: Option<String>,
    /// The required resource owner's username.
    pub username: String,
    /// The required resource owner's password.
    pub password: String,
    /// Scopes requested by the client, in submission order.
    pub scopes: Vec<String>,
    /// Optional client identifier.
    pub client_id: Option<String>,
    /// Optional client secret.
    pub client_secret: Option<String>,
}

impl fmt::Debug for OAuth2PasswordRequestForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2PasswordRequestForm")
            .field("grant_type", &self.grant_type)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("scopes", &self.scopes)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl FromRequest for OAuth2PasswordRequestForm {
    type Error = FormExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn body_media_type() -> Option<&'static str> {
        Some("application/x-www-form-urlencoded")
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        if !optional_form_present(ctx, req).await? {
            return Ok(None);
        }
        Self::from_request(ctx, req).await.map(Some)
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let Form(mut fields) =
            Form::<std::collections::BTreeMap<String, String>>::from_request(ctx, req).await?;
        let mut errors = ValidationErrors::new();
        let username = fields.remove("username").unwrap_or_else(|| {
            errors.push(ValidationError::missing(crate::error::loc::body_field(
                "username",
            )));
            String::new()
        });
        let password = fields.remove("password").unwrap_or_else(|| {
            errors.push(ValidationError::missing(crate::error::loc::body_field(
                "password",
            )));
            String::new()
        });
        let grant_type = fields.remove("grant_type");
        if let Some(grant_type) = &grant_type
            && grant_type != "password"
        {
            errors.push(
                ValidationError::pattern_mismatch(
                    crate::error::loc::body_field("grant_type"),
                    "^password$",
                )
                .with_input(serde_json::Value::String(grant_type.clone())),
            );
        }
        if !errors.is_empty() {
            return Err(FormExtractError {
                kind: FormExtractErrorKind::Validation(Box::new(errors)),
            });
        }

        let scopes = fields
            .remove("scope")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        Ok(Self {
            grant_type,
            username,
            password,
            scopes,
            client_id: fields.remove("client_id"),
            client_secret: fields.remove("client_secret"),
        })
    }
}

/// OAuth2 password token form that requires `grant_type=password`.
///
/// All other fields and extraction behavior match [`OAuth2PasswordRequestForm`].
/// The validated grant type is available as a `String`, and `Debug` redacts
/// the password and client secret.
pub struct OAuth2PasswordRequestFormStrict {
    /// The required grant type; always `password` after extraction.
    pub grant_type: String,
    /// The required resource owner's username.
    pub username: String,
    /// The required resource owner's password.
    pub password: String,
    /// Scopes requested by the client, in submission order.
    pub scopes: Vec<String>,
    /// Optional client identifier.
    pub client_id: Option<String>,
    /// Optional client secret.
    pub client_secret: Option<String>,
}

impl fmt::Debug for OAuth2PasswordRequestFormStrict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuth2PasswordRequestFormStrict")
            .field("grant_type", &self.grant_type)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("scopes", &self.scopes)
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl FromRequest for OAuth2PasswordRequestFormStrict {
    type Error = FormExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn body_media_type() -> Option<&'static str> {
        Some("application/x-www-form-urlencoded")
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        if !optional_form_present(ctx, req).await? {
            return Ok(None);
        }
        Self::from_request(ctx, req).await.map(Some)
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let form = OAuth2PasswordRequestForm::from_request(ctx, req).await?;
        let grant_type = form.grant_type.ok_or_else(|| FormExtractError {
            kind: FormExtractErrorKind::Validation(Box::new(ValidationErrors::single(
                ValidationError::missing(crate::error::loc::body_field("grant_type")),
            ))),
        })?;
        Ok(Self {
            grant_type,
            username: form.username,
            password: form.password,
            scopes: form.scopes,
            client_id: form.client_id,
            client_secret: form.client_secret,
        })
    }
}

fn oauth2_password_form_schema(strict: bool) -> fastapi_openapi::Schema {
    use fastapi_openapi::Schema;

    let properties = std::collections::HashMap::from([
        (
            "grant_type".to_owned(),
            Schema::string_enum(vec!["password".to_owned()]),
        ),
        ("username".to_owned(), Schema::string()),
        (
            "password".to_owned(),
            Schema::string().with_format("password"),
        ),
        ("scope".to_owned(), Schema::string()),
        ("client_id".to_owned(), Schema::string()),
        (
            "client_secret".to_owned(),
            Schema::string().with_format("password"),
        ),
    ]);
    let mut required = vec!["username".to_owned(), "password".to_owned()];
    if strict {
        required.insert(0, "grant_type".to_owned());
    }
    Schema::object(properties, required)
}

impl fastapi_openapi::JsonSchema for OAuth2PasswordRequestForm {
    fn schema() -> fastapi_openapi::Schema {
        oauth2_password_form_schema(false)
    }

    fn schema_name() -> Option<&'static str> {
        Some("OAuth2PasswordRequestForm")
    }
}

impl fastapi_openapi::JsonSchema for OAuth2PasswordRequestFormStrict {
    fn schema() -> fastapi_openapi::Schema {
        oauth2_password_form_schema(true)
    }

    fn schema_name() -> Option<&'static str> {
        Some("OAuth2PasswordRequestFormStrict")
    }
}

// ============================================================================
// HTTP Basic Auth Extractor
// ============================================================================

/// HTTP Basic Authentication credentials extractor.
///
/// Extracts username and password from the `Authorization` header using
/// the Basic authentication scheme (RFC 7617). The header value is expected
/// to be `Basic <base64(username:password)>`.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::BasicAuth;
///
/// async fn protected_route(auth: BasicAuth) -> impl IntoResponse {
///     format!("Hello, {}!", auth.username)
/// }
/// ```
///
/// # Error Responses
///
/// Returns **401 Unauthorized** with `WWW-Authenticate: Basic` header when:
/// - Authorization header is missing
/// - Header doesn't use Basic scheme
/// - Base64 decoding fails
/// - Decoded value doesn't contain a colon separator
///
/// # Optional Extraction
///
/// Use `Option<BasicAuth>` to make authentication optional:
///
/// ```ignore
/// async fn maybe_protected(auth: Option<BasicAuth>) -> impl IntoResponse {
///     match auth {
///         Some(creds) => format!("Hello, {}!", creds.username),
///         None => "Hello, anonymous!".to_string(),
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub struct BasicAuth {
    /// The extracted username.
    pub username: String,
    /// The extracted password (may be empty).
    pub password: String,
}

impl BasicAuth {
    /// Create new BasicAuth credentials.
    #[must_use]
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }

    /// Get the username.
    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Get the password.
    #[must_use]
    pub fn password(&self) -> &str {
        &self.password
    }

    /// Decode a base64-encoded credentials string.
    fn decode_credentials(encoded: &str) -> Option<(String, String)> {
        // Base64 decode
        let decoded_bytes = base64_decode(encoded)?;
        // RFC 7617 excludes ASCII control characters from both components.
        if decoded_bytes.iter().any(u8::is_ascii_control) {
            return None;
        }
        let decoded = std::str::from_utf8(&decoded_bytes).ok()?;

        // Split on first colon (password may contain colons)
        let colon_pos = decoded.find(':')?;
        let username = decoded[..colon_pos].to_string();
        let password = decoded[colon_pos + 1..].to_string();

        Some((username, password))
    }
}

/// Decode canonical RFC 4648 base64 using the standard alphabet. Basic
/// credentials must consume complete quartets, with exact terminal padding
/// and zero pad bits; otherwise a malformed suffix can decode to a valid prefix.
#[allow(clippy::cast_sign_loss)] // value is validated >= 0 before cast
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    const DECODE_TABLE: [i8; 256] = {
        let mut table = [-1i8; 256];
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut i = 0;
        while i < 64 {
            table[alphabet[i] as usize] = i as i8;
            i += 1;
        }
        table
    };

    let unpadded = input.trim_end_matches('=');
    let padding = input.len() - unpadded.len();
    if !input.len().is_multiple_of(4)
        || !matches!((padding, unpadded.len() % 4), (0, 0) | (1, 3) | (2, 2))
    {
        return None;
    }
    let bytes = unpadded.as_bytes();
    let output_len = bytes.len() * 3 / 4;
    let mut output = Vec::with_capacity(output_len);

    let mut buffer = 0u32;
    let mut bits_collected = 0;

    for &byte in bytes {
        let value = DECODE_TABLE[byte as usize];
        if value < 0 {
            return None; // Invalid character
        }
        buffer = (buffer << 6) | (value as u32);
        bits_collected += 6;

        if bits_collected >= 8 {
            bits_collected -= 8;
            output.push((buffer >> bits_collected) as u8);
        }
    }

    if buffer & ((1 << bits_collected) - 1) != 0 {
        return None;
    }
    Some(output)
}

/// Error when HTTP Basic Auth extraction fails.
#[derive(Debug, Clone)]
pub struct BasicAuthError {
    /// The kind of error that occurred.
    pub kind: BasicAuthErrorKind,
}

/// The specific kind of Basic Auth error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasicAuthErrorKind {
    /// Authorization header is missing.
    MissingHeader,
    /// More than one Authorization field was supplied.
    DuplicateHeader,
    /// Authorization header doesn't use Basic scheme.
    InvalidScheme,
    /// Base64 decoding failed.
    InvalidEncoding,
    /// Decoded string doesn't contain colon separator.
    InvalidFormat,
}

impl BasicAuthError {
    /// Create an ambiguous credentials error.
    #[must_use]
    pub fn duplicate_header() -> Self {
        Self {
            kind: BasicAuthErrorKind::DuplicateHeader,
        }
    }

    /// Create a missing header error.
    #[must_use]
    pub fn missing_header() -> Self {
        Self {
            kind: BasicAuthErrorKind::MissingHeader,
        }
    }

    /// Create an invalid scheme error.
    #[must_use]
    pub fn invalid_scheme() -> Self {
        Self {
            kind: BasicAuthErrorKind::InvalidScheme,
        }
    }

    /// Create an invalid encoding error.
    #[must_use]
    pub fn invalid_encoding() -> Self {
        Self {
            kind: BasicAuthErrorKind::InvalidEncoding,
        }
    }

    /// Create an invalid format error.
    #[must_use]
    pub fn invalid_format() -> Self {
        Self {
            kind: BasicAuthErrorKind::InvalidFormat,
        }
    }
}

impl fmt::Display for BasicAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            BasicAuthErrorKind::MissingHeader => {
                write!(f, "Missing Authorization header")
            }
            BasicAuthErrorKind::DuplicateHeader => {
                write!(f, "Multiple Authorization headers are not allowed")
            }
            BasicAuthErrorKind::InvalidScheme => {
                write!(f, "Authorization header must use Basic scheme")
            }
            BasicAuthErrorKind::InvalidEncoding => {
                write!(f, "Invalid base64 encoding in Authorization header")
            }
            BasicAuthErrorKind::InvalidFormat => {
                write!(f, "Invalid format in Basic auth credentials")
            }
        }
    }
}

impl IntoResponse for BasicAuthError {
    fn into_response(self) -> crate::response::Response {
        use crate::response::{Response, ResponseBody, StatusCode};

        let message = match self.kind {
            BasicAuthErrorKind::MissingHeader => "Not authenticated",
            BasicAuthErrorKind::DuplicateHeader => "Multiple Authorization headers are not allowed",
            BasicAuthErrorKind::InvalidScheme => "Invalid authentication credentials",
            BasicAuthErrorKind::InvalidEncoding => "Invalid authentication credentials",
            BasicAuthErrorKind::InvalidFormat => "Invalid authentication credentials",
        };

        let body = serde_json::json!({
            "detail": message
        });

        let duplicate = self.kind == BasicAuthErrorKind::DuplicateHeader;
        let response = Response::with_status(if duplicate {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNAUTHORIZED
        })
        .header("content-type", b"application/json".to_vec())
        .body(ResponseBody::Bytes(body.to_string().into_bytes()));
        if duplicate {
            response
        } else {
            response.header("www-authenticate", b"Basic realm=\"api\"".to_vec())
        }
    }
}

impl FromRequest for BasicAuth {
    type Error = BasicAuthError;

    fn is_missing(error: &Self::Error) -> bool {
        error.kind == BasicAuthErrorKind::MissingHeader
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        if has_other_authorization_scheme(req, "Basic") {
            return Ok(None);
        }
        extract_optional::<Self>(ctx, req).await
    }

    fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
        Some(fastapi_openapi::SecurityMetadata::new(
            "BasicAuth",
            fastapi_openapi::SecurityScheme::basic(),
        ))
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let auth_header = authorization_header(req)
            .map_err(|_| BasicAuthError::duplicate_header())?
            .ok_or_else(BasicAuthError::missing_header)?;

        // Convert to string
        let auth_str =
            std::str::from_utf8(auth_header).map_err(|_| BasicAuthError::invalid_encoding())?;

        let encoded = token_credential(auth_str, "Basic").map_err(|error| match error {
            TokenCredentialError::InvalidScheme => BasicAuthError::invalid_scheme(),
            TokenCredentialError::Empty | TokenCredentialError::InvalidFormat => {
                BasicAuthError::invalid_format()
            }
        })?;

        // Reject excessively long credentials to prevent memory/DoS issues
        const MAX_ENCODED_LEN: usize = 8192;
        if encoded.len() > MAX_ENCODED_LEN {
            return Err(BasicAuthError::invalid_format());
        }

        // Decode and parse credentials
        let (username, password) =
            BasicAuth::decode_credentials(encoded).ok_or_else(BasicAuthError::invalid_format)?;

        Ok(BasicAuth::new(username, password))
    }
}

// ============================================================================
// Bearer Token Extractor
// ============================================================================

/// Bearer token extractor for `Authorization: Bearer <token>`.
///
/// This is a lightweight alternative to the OAuth2-specific extractor when you
/// just want a token string and will validate it yourself (e.g. JWT).
#[derive(Debug, Clone)]
pub struct BearerToken {
    token: String,
}

impl BearerToken {
    /// Create a new bearer token wrapper.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
        }
    }

    /// Access the token string (without the `Bearer ` prefix).
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }
}

/// Error when bearer token extraction fails.
#[derive(Debug, Clone)]
pub struct BearerTokenError {
    /// The kind of error that occurred.
    pub kind: BearerTokenErrorKind,
}

/// The specific kind of bearer token error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BearerTokenErrorKind {
    /// Authorization header is missing.
    MissingHeader,
    /// More than one Authorization field was supplied.
    DuplicateHeader,
    /// Authorization header isn't valid UTF-8.
    InvalidUtf8,
    /// Authorization header doesn't use the Bearer scheme.
    InvalidScheme,
    /// Authorization header has `Bearer` but no token value.
    EmptyToken,
    /// The complete credential does not follow the Bearer token grammar.
    InvalidFormat,
}

impl BearerTokenError {
    /// Create an ambiguous credentials error.
    #[must_use]
    pub fn duplicate_header() -> Self {
        Self {
            kind: BearerTokenErrorKind::DuplicateHeader,
        }
    }

    #[must_use]
    pub fn missing_header() -> Self {
        Self {
            kind: BearerTokenErrorKind::MissingHeader,
        }
    }

    #[must_use]
    pub fn invalid_utf8() -> Self {
        Self {
            kind: BearerTokenErrorKind::InvalidUtf8,
        }
    }

    #[must_use]
    pub fn invalid_scheme() -> Self {
        Self {
            kind: BearerTokenErrorKind::InvalidScheme,
        }
    }

    #[must_use]
    pub fn empty_token() -> Self {
        Self {
            kind: BearerTokenErrorKind::EmptyToken,
        }
    }

    /// Create a malformed credential error.
    #[must_use]
    pub fn invalid_format() -> Self {
        Self {
            kind: BearerTokenErrorKind::InvalidFormat,
        }
    }
}

impl fmt::Display for BearerTokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            BearerTokenErrorKind::MissingHeader => write!(f, "Missing Authorization header"),
            BearerTokenErrorKind::DuplicateHeader => {
                write!(f, "Multiple Authorization headers are not allowed")
            }
            BearerTokenErrorKind::InvalidUtf8 => write!(f, "Invalid Authorization header encoding"),
            BearerTokenErrorKind::InvalidScheme => {
                write!(f, "Authorization header must use Bearer scheme")
            }
            BearerTokenErrorKind::EmptyToken => write!(f, "Bearer token is empty"),
            BearerTokenErrorKind::InvalidFormat => {
                write!(f, "Invalid format in Bearer credentials")
            }
        }
    }
}

impl IntoResponse for BearerTokenError {
    fn into_response(self) -> crate::response::Response {
        use crate::response::{Response, ResponseBody, StatusCode};

        // Match FastAPI's typical shape for auth failures: 401 + WWW-Authenticate.
        let detail = match self.kind {
            BearerTokenErrorKind::MissingHeader => "Not authenticated",
            BearerTokenErrorKind::DuplicateHeader => {
                "Multiple Authorization headers are not allowed"
            }
            BearerTokenErrorKind::InvalidUtf8 => "Invalid authentication credentials",
            BearerTokenErrorKind::InvalidScheme => "Invalid authentication credentials",
            BearerTokenErrorKind::EmptyToken => "Invalid authentication credentials",
            BearerTokenErrorKind::InvalidFormat => "Invalid authentication credentials",
        };

        let body = serde_json::json!({ "detail": detail });
        let duplicate = self.kind == BearerTokenErrorKind::DuplicateHeader;
        let response = Response::with_status(if duplicate {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNAUTHORIZED
        })
        .header("content-type", b"application/json".to_vec())
        .body(ResponseBody::Bytes(body.to_string().into_bytes()));
        if duplicate {
            response
        } else {
            response.header("www-authenticate", b"Bearer".to_vec())
        }
    }
}

impl FromRequest for BearerToken {
    type Error = BearerTokenError;

    fn is_missing(error: &Self::Error) -> bool {
        error.kind == BearerTokenErrorKind::MissingHeader
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        if has_other_authorization_scheme(req, "Bearer") {
            return Ok(None);
        }
        extract_optional::<Self>(ctx, req).await
    }

    fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
        Some(fastapi_openapi::SecurityMetadata::new(
            "BearerToken",
            fastapi_openapi::SecurityScheme::bearer(),
        ))
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let auth_header = authorization_header(req)
            .map_err(|_| BearerTokenError::duplicate_header())?
            .ok_or_else(BearerTokenError::missing_header)?;

        let auth_str =
            std::str::from_utf8(auth_header).map_err(|_| BearerTokenError::invalid_utf8())?;

        let token = token_credential(auth_str, "Bearer").map_err(|error| match error {
            TokenCredentialError::InvalidScheme => BearerTokenError::invalid_scheme(),
            TokenCredentialError::Empty => BearerTokenError::empty_token(),
            TokenCredentialError::InvalidFormat => BearerTokenError::invalid_format(),
        })?;

        // Reject excessively long tokens to prevent memory/DoS issues
        const MAX_TOKEN_LEN: usize = 8192;
        if token.len() > MAX_TOKEN_LEN {
            return Err(BearerTokenError::empty_token());
        }

        Ok(BearerToken::new(token.to_string()))
    }
}

// ============================================================================
// API Key Extractor
// ============================================================================

pub use fastapi_openapi::ApiKeyLocation;

/// API key authentication extractor.
///
/// Extracts an API key from a configurable location (header, query, or cookie).
/// The default location is the `X-API-Key` header.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::ApiKey;
///
/// async fn protected(key: ApiKey) -> impl IntoResponse {
///     format!("API key: {}", key.key)
/// }
/// ```
///
/// # Custom Configuration
///
/// Store `ApiKeyConfig` in application state to customize extraction. A
/// configuration in the request extensions takes precedence for that request.
/// Only the configured source is consulted; a missing key does not fall back
/// to the default header or another credential location.
///
/// ```ignore
/// let app = App::builder()
///     .state(ApiKeyConfig::query("api_key"))
///     // Register protected handlers here.
///     .build();
///
/// // Other sources:
/// ApiKeyConfig::header("Authorization")
/// ApiKeyConfig::cookie("session_key")
/// ```
#[derive(Debug, Clone)]
pub struct ApiKey {
    /// The extracted API key value.
    pub key: String,
}

impl ApiKey {
    /// Create a new API key.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self { key: key.into() }
    }

    /// Get the key value.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Consume self and return the key.
    #[must_use]
    pub fn into_key(self) -> String {
        self.key
    }
}

impl Deref for ApiKey {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.key
    }
}

/// Configuration for API key extraction.
#[derive(Debug, Clone)]
pub struct ApiKeyConfig {
    /// Name of the header/query param/cookie.
    pub name: String,
    /// Where to look for the API key.
    pub location: ApiKeyLocation,
    /// Description for OpenAPI documentation.
    pub description: Option<String>,
}

impl Default for ApiKeyConfig {
    fn default() -> Self {
        Self {
            name: "X-API-Key".to_string(),
            location: ApiKeyLocation::Header,
            description: None,
        }
    }
}

impl ApiKeyConfig {
    fn metadata(&self) -> fastapi_openapi::SecurityMetadata {
        fastapi_openapi::SecurityMetadata::new(
            "ApiKey",
            fastapi_openapi::SecurityScheme::ApiKey {
                name: self.name.clone(),
                location: self.location,
                description: self.description.clone(),
            },
        )
    }

    /// Create a config for header-based API key.
    #[must_use]
    pub fn header(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            location: ApiKeyLocation::Header,
            description: None,
        }
    }

    /// Create a config for query-based API key.
    #[must_use]
    pub fn query(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            location: ApiKeyLocation::Query,
            description: None,
        }
    }

    /// Create a config for cookie-based API key.
    #[must_use]
    pub fn cookie(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            location: ApiKeyLocation::Cookie,
            description: None,
        }
    }

    /// Set description for OpenAPI.
    #[must_use]
    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }
}

/// Error when API key extraction fails.
#[derive(Debug, Clone)]
pub struct ApiKeyError {
    /// The kind of error.
    pub kind: ApiKeyErrorKind,
    /// Location where the key was expected.
    pub location: ApiKeyLocation,
    /// Name of the expected key.
    pub name: String,
}

/// The specific kind of API key error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKeyErrorKind {
    /// API key is missing.
    Missing,
    /// API key is empty.
    Empty,
    /// The header carrying the key is not valid UTF-8.
    InvalidUtf8,
    /// The configured source contains more than one value for the key.
    Duplicate,
}

impl ApiKeyError {
    /// Create a missing key error.
    #[must_use]
    pub fn missing(location: ApiKeyLocation, name: impl Into<String>) -> Self {
        Self {
            kind: ApiKeyErrorKind::Missing,
            location,
            name: name.into(),
        }
    }

    /// Create an empty key error.
    #[must_use]
    pub fn empty(location: ApiKeyLocation, name: impl Into<String>) -> Self {
        Self {
            kind: ApiKeyErrorKind::Empty,
            location,
            name: name.into(),
        }
    }

    /// Create an invalid header encoding error.
    #[must_use]
    pub fn invalid_utf8(location: ApiKeyLocation, name: impl Into<String>) -> Self {
        Self {
            kind: ApiKeyErrorKind::InvalidUtf8,
            location,
            name: name.into(),
        }
    }

    /// Create an ambiguous API key error.
    #[must_use]
    pub fn duplicate(location: ApiKeyLocation, name: impl Into<String>) -> Self {
        Self {
            kind: ApiKeyErrorKind::Duplicate,
            location,
            name: name.into(),
        }
    }
}

impl fmt::Display for ApiKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let location_name = match self.location {
            ApiKeyLocation::Header => "header",
            ApiKeyLocation::Query => "query parameter",
            ApiKeyLocation::Cookie => "cookie",
        };
        match self.kind {
            ApiKeyErrorKind::Missing => {
                write!(f, "Missing API key in {} '{}'", location_name, self.name)
            }
            ApiKeyErrorKind::Empty => {
                write!(f, "Empty API key in {} '{}'", location_name, self.name)
            }
            ApiKeyErrorKind::InvalidUtf8 => {
                write!(
                    f,
                    "Invalid UTF-8 for API key in {} '{}'",
                    location_name, self.name
                )
            }
            ApiKeyErrorKind::Duplicate => {
                write!(f, "Multiple API keys in {} '{}'", location_name, self.name)
            }
        }
    }
}

impl IntoResponse for ApiKeyError {
    fn into_response(self) -> crate::response::Response {
        use crate::response::{Response, ResponseBody, StatusCode};

        let duplicate = self.kind == ApiKeyErrorKind::Duplicate;
        let body = serde_json::json!({
            "detail": if duplicate {
                "Multiple API key values are not allowed"
            } else {
                "Not authenticated"
            }
        });

        Response::with_status(if duplicate {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNAUTHORIZED
        })
        .header("content-type", b"application/json".to_vec())
        .body(ResponseBody::Bytes(body.to_string().into_bytes()))
    }
}

impl FromRequest for ApiKey {
    type Error = ApiKeyError;

    fn is_missing(error: &Self::Error) -> bool {
        error.kind == ApiKeyErrorKind::Missing
    }

    fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
        Some(ApiKeyConfig::default().metadata())
    }

    fn security_metadata_with_state(
        state: &crate::app::StateContainer,
    ) -> Option<fastapi_openapi::SecurityMetadata> {
        state
            .get_ref::<ApiKeyConfig>()
            .map(ApiKeyConfig::metadata)
            .or_else(Self::security_metadata)
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let (name, location) = extractor_config::<ApiKeyConfig>(req)
            .map_or(("X-API-Key", ApiKeyLocation::Header), |config| {
                (config.name.as_str(), config.location)
            });

        let key = match location {
            ApiKeyLocation::Header => {
                let mut fields = req.headers().get_all(name);
                let first = fields.next();
                if fields.next().is_some() {
                    return Err(ApiKeyError::duplicate(location, name));
                }
                first
                    .map(|value| {
                        std::str::from_utf8(value)
                            .map(str::trim)
                            .map(str::to_owned)
                            .map_err(|_| ApiKeyError::invalid_utf8(location, name))
                    })
                    .transpose()?
            }
            ApiKeyLocation::Query => {
                let params = QueryParams::for_request(req);
                let mut values = params
                    .pairs()
                    .iter()
                    .filter(|(key, _)| key == name)
                    .map(|(_, value)| value);
                let first = values.next();
                if values.next().is_some() {
                    return Err(ApiKeyError::duplicate(location, name));
                }
                first.cloned()
            }
            ApiKeyLocation::Cookie => {
                let mut selected = None;
                for field in req.headers().get_all("cookie") {
                    let header = std::str::from_utf8(field)
                        .map_err(|_| ApiKeyError::invalid_utf8(location, name))?;
                    for (_, value) in
                        parse_cookies(header).filter(|(cookie_name, _)| *cookie_name == name)
                    {
                        if selected.is_some() {
                            return Err(ApiKeyError::duplicate(location, name));
                        }
                        selected = Some(value.to_owned());
                    }
                }
                selected
            }
        }
        .ok_or_else(|| ApiKeyError::missing(location, name))?;

        if key.is_empty() {
            return Err(ApiKeyError::empty(location, name));
        }

        Ok(ApiKey::new(key))
    }
}

// ============================================================================
// Cookie Extractor
// ============================================================================

/// Trait for cookie name markers (similar to HeaderName).
///
/// Implement this trait to create a type-safe cookie extractor.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::{CookieName, Cookie};
///
/// struct SessionId;
/// impl CookieName for SessionId {
///     const NAME: &'static str = "session_id";
/// }
///
/// async fn get_session(Cookie(session): Cookie<String, SessionId>) -> impl IntoResponse {
///     format!("Session: {}", session)
/// }
/// ```
pub trait CookieName {
    /// The cookie name as it appears in the Cookie header.
    const NAME: &'static str;
}

/// Cookie value extractor.
///
/// Extracts a single cookie value from the `Cookie` request header using
/// a type-safe name marker.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::{Cookie, CookieName};
///
/// struct SessionId;
/// impl CookieName for SessionId {
///     const NAME: &'static str = "session_id";
/// }
///
/// async fn get_session(Cookie(session): Cookie<String, SessionId>) -> impl IntoResponse {
///     format!("Session: {}", session)
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Cookie<T, N> {
    /// The extracted cookie value.
    pub value: T,
    _marker: std::marker::PhantomData<N>,
}

impl<T, N> Cookie<T, N> {
    /// Create a new cookie wrapper.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self {
            value,
            _marker: std::marker::PhantomData,
        }
    }

    /// Unwrap the inner value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T, N> Deref for Cookie<T, N> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T, N> DerefMut for Cookie<T, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

/// Error when cookie extraction fails.
#[derive(Debug, Clone)]
pub struct CookieExtractError {
    /// The cookie name that was expected.
    pub name: String,
    /// The kind of error.
    pub kind: CookieExtractErrorKind,
}

/// The specific kind of cookie extraction error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CookieExtractErrorKind {
    /// No Cookie header present.
    NoCookieHeader,
    /// Cookie with given name not found.
    NotFound,
    /// Cookie value is empty.
    Empty,
    /// Failed to parse cookie value.
    ParseError,
}

impl CookieExtractError {
    /// Create a no cookie header error.
    #[must_use]
    pub fn no_header(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: CookieExtractErrorKind::NoCookieHeader,
        }
    }

    /// Create a not found error.
    #[must_use]
    pub fn not_found(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: CookieExtractErrorKind::NotFound,
        }
    }

    /// Create an empty value error.
    #[must_use]
    pub fn empty(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: CookieExtractErrorKind::Empty,
        }
    }

    /// Create a parse error.
    #[must_use]
    pub fn parse_error(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: CookieExtractErrorKind::ParseError,
        }
    }
}

impl fmt::Display for CookieExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            CookieExtractErrorKind::NoCookieHeader => {
                write!(f, "No Cookie header in request")
            }
            CookieExtractErrorKind::NotFound => {
                write!(f, "Cookie '{}' not found", self.name)
            }
            CookieExtractErrorKind::Empty => {
                write!(f, "Cookie '{}' is empty", self.name)
            }
            CookieExtractErrorKind::ParseError => {
                write!(f, "Failed to parse cookie '{}'", self.name)
            }
        }
    }
}

impl IntoResponse for CookieExtractError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        Ok(self.validation_errors())
    }

    fn into_response(self) -> crate::response::Response {
        self.validation_errors().into_response()
    }
}

impl CookieExtractError {
    fn validation_errors(self) -> ValidationErrors {
        ValidationErrors::single(
            ValidationError::missing(crate::error::loc::cookie(&self.name))
                .with_msg(format!("Cookie '{}' is required", self.name)),
        )
    }
}

/// Parse cookies from the Cookie header.
fn parse_cookies(header: &str) -> impl Iterator<Item = (&str, &str)> {
    header.split(';').filter_map(|cookie| {
        let cookie = cookie.trim();
        let eq_pos = cookie.find('=')?;
        let name = cookie[..eq_pos].trim();
        let value = cookie[eq_pos + 1..].trim();
        Some((name, value))
    })
}

impl<T, N> FromRequest for Cookie<T, N>
where
    T: FromHeaderValue + Send + Sync + 'static,
    N: CookieName + Send + Sync + 'static,
{
    type Error = CookieExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn is_missing(error: &Self::Error) -> bool {
        matches!(
            error.kind,
            CookieExtractErrorKind::NoCookieHeader | CookieExtractErrorKind::NotFound
        )
    }

    fn validation_location() -> Vec<crate::error::LocItem> {
        vec![
            crate::error::LocItem::field("cookie"),
            crate::error::LocItem::field(N::NAME),
        ]
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let cookie_name = N::NAME;

        // Get Cookie header
        let cookie_header = req
            .headers()
            .get("cookie")
            .ok_or_else(|| CookieExtractError::no_header(cookie_name))?;

        let cookie_str = std::str::from_utf8(cookie_header)
            .map_err(|_| CookieExtractError::parse_error(cookie_name))?;

        // Parse cookies and find the one we want
        for (name, value) in parse_cookies(cookie_str) {
            if name == cookie_name {
                if value.is_empty() {
                    return Err(CookieExtractError::empty(cookie_name));
                }
                let parsed = T::from_header_value(value)
                    .map_err(|_| CookieExtractError::parse_error(cookie_name))?;
                return Ok(Cookie::new(parsed));
            }
        }

        Err(CookieExtractError::not_found(cookie_name))
    }
}

// Common cookie name markers
/// Session ID cookie marker.
pub struct SessionId;
impl CookieName for SessionId {
    const NAME: &'static str = "session_id";
}

/// CSRF token cookie marker.
pub struct CsrfToken;
impl CookieName for CsrfToken {
    const NAME: &'static str = "csrf_token";
}

/// CSRF token cookie marker (compat alias used by some middleware/tests).
pub struct CsrfTokenCookie;
impl CookieName for CsrfTokenCookie {
    const NAME: &'static str = "csrf_token";
}

// ============================================================================
// Form Data Extractor
// ============================================================================

/// URL-encoded form data extractor.
///
/// Extracts `application/x-www-form-urlencoded` form data from the request body
/// and deserializes it into the target type using serde.
///
/// # Example
///
/// ```ignore
/// use fastapi_core::Form;
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct LoginForm {
///     username: String,
///     password: String,
/// }
///
/// async fn login(Form(form): Form<LoginForm>) -> impl IntoResponse {
///     format!("Login attempt for: {}", form.username)
/// }
/// ```
///
/// # Content-Type
///
/// This extractor expects the `Content-Type` header to be
/// `application/x-www-form-urlencoded`. Other content types will result
/// in an error.
///
/// # Error Responses
///
/// Invalid fields return 422, an unsupported media type returns 415, an
/// unreadable body returns 400, and a body over the size limit returns 413.
/// Repeated fields deserialize into sequences in submission order. For scalar
/// fields the last value wins. Both `tag=a&tag=b` and `tag[]=a&tag[]=b`
/// are supported for sequences.
#[derive(Debug, Clone)]
pub struct Form<T>(pub T);

impl<T> Form<T> {
    /// Create a new Form wrapper.
    #[must_use]
    pub fn new(value: T) -> Self {
        Self(value)
    }

    /// Unwrap the inner value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for Form<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Form<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Error when form extraction fails.
#[derive(Debug)]
pub struct FormExtractError {
    /// The kind of error.
    pub kind: FormExtractErrorKind,
}

/// The specific kind of form extraction error.
#[derive(Debug)]
pub enum FormExtractErrorKind {
    /// The Content-Type field is malformed or appears more than once.
    InvalidContentType(String),
    /// Wrong content type.
    WrongContentType {
        /// The actual content type received.
        actual: Option<String>,
    },
    /// Failed to read body.
    ReadError(String),
    /// Request cancellation or an exhausted runtime budget stopped body extraction.
    Cancelled,
    /// The request or runtime deadline elapsed before the body was complete.
    DeadlineExceeded,
    /// Body exceeds configured limit.
    PayloadTooLarge { size: usize, limit: usize },
    /// Failed to deserialize.
    DeserializeError(String),
    /// Typed field errors, including the body field name and invalid input.
    Validation(Box<ValidationErrors>),
}

impl FormExtractError {
    /// Create a wrong content type error.
    #[must_use]
    pub fn wrong_content_type(actual: Option<String>) -> Self {
        Self {
            kind: FormExtractErrorKind::WrongContentType { actual },
        }
    }

    /// Create a read error.
    #[must_use]
    pub fn read_error(msg: impl Into<String>) -> Self {
        Self {
            kind: FormExtractErrorKind::ReadError(msg.into()),
        }
    }

    /// Create a payload-too-large error.
    #[must_use]
    pub fn payload_too_large(size: usize, limit: usize) -> Self {
        Self {
            kind: FormExtractErrorKind::PayloadTooLarge { size, limit },
        }
    }

    /// Create a deserialization error.
    #[must_use]
    pub fn deserialize_error(msg: impl Into<String>) -> Self {
        Self {
            kind: FormExtractErrorKind::DeserializeError(msg.into()),
        }
    }
}

impl From<BodyReadError> for FormExtractError {
    fn from(error: BodyReadError) -> Self {
        match error {
            BodyReadError::Stream(RequestBodyStreamError::TooLarge { received, max }) => {
                Self::payload_too_large(received, max)
            }
            BodyReadError::Stream(error) => Self::read_error(error.to_string()),
            BodyReadError::Cancelled => Self {
                kind: FormExtractErrorKind::Cancelled,
            },
            BodyReadError::DeadlineExceeded => Self {
                kind: FormExtractErrorKind::DeadlineExceeded,
            },
        }
    }
}

impl fmt::Display for FormExtractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            FormExtractErrorKind::InvalidContentType(message) => f.write_str(message),
            FormExtractErrorKind::WrongContentType { actual } => {
                if let Some(ct) = actual {
                    write!(
                        f,
                        "Expected content-type 'application/x-www-form-urlencoded', got '{}'",
                        ct
                    )
                } else {
                    write!(
                        f,
                        "Expected content-type 'application/x-www-form-urlencoded', none provided"
                    )
                }
            }
            FormExtractErrorKind::ReadError(msg) => {
                write!(f, "Failed to read form body: {}", msg)
            }
            FormExtractErrorKind::Cancelled => write!(f, "request cancelled"),
            FormExtractErrorKind::DeadlineExceeded => write!(f, "request body deadline exceeded"),
            FormExtractErrorKind::PayloadTooLarge { size, limit } => {
                write!(
                    f,
                    "Request body too large: {size} bytes exceeds {limit} byte limit"
                )
            }
            FormExtractErrorKind::DeserializeError(msg) => {
                write!(f, "Failed to deserialize form data: {}", msg)
            }
            FormExtractErrorKind::Validation(errors) => errors.fmt(f),
        }
    }
}

impl IntoResponse for FormExtractError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        match self.kind {
            FormExtractErrorKind::Validation(errors) => Ok(*errors),
            _ => Err(self),
        }
    }

    fn into_response(self) -> crate::response::Response {
        use crate::response::{Response, ResponseBody, StatusCode};

        if let FormExtractErrorKind::Validation(errors) = self.kind {
            return (*errors).into_response();
        }

        let (status, detail) = match &self.kind {
            FormExtractErrorKind::InvalidContentType(_) => {
                (StatusCode::BAD_REQUEST, self.to_string())
            }
            FormExtractErrorKind::WrongContentType { .. } => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, self.to_string())
            }
            FormExtractErrorKind::ReadError(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            FormExtractErrorKind::Cancelled => {
                (StatusCode::CLIENT_CLOSED_REQUEST, self.to_string())
            }
            FormExtractErrorKind::DeadlineExceeded => {
                (StatusCode::GATEWAY_TIMEOUT, self.to_string())
            }
            FormExtractErrorKind::PayloadTooLarge { .. } => {
                (StatusCode::PAYLOAD_TOO_LARGE, self.to_string())
            }
            FormExtractErrorKind::DeserializeError(msg) => {
                (StatusCode::UNPROCESSABLE_ENTITY, msg.clone())
            }
            FormExtractErrorKind::Validation(_) => unreachable!("handled above"),
        };

        let body = serde_json::json!({
            "detail": detail
        });

        Response::with_status(status)
            .header("content-type", b"application/json".to_vec())
            .body(ResponseBody::Bytes(body.to_string().into_bytes()))
    }
}

/// Decode each field according to its target type. Scalar fields keep their last
/// submitted value, while sequence fields see every occurrence in submission order.
fn deserialize_form<T: DeserializeOwned>(body: &str) -> Result<T, FormExtractError> {
    let pairs = QueryParams::parse(body);
    deserialize_form_fields(
        pairs
            .pairs()
            .iter()
            .map(|(k, v)| Ok((k.as_str(), v.as_str()))),
    )
}

fn deserialize_form_fields<'a, T: DeserializeOwned>(
    pairs: impl Iterator<Item = Result<(&'a str, &'a str), FormExtractError>>,
) -> Result<T, FormExtractError> {
    let mut fields = std::collections::BTreeMap::new();
    for entry in pairs {
        let (name, value) = entry?;
        let (name, kind) = name
            .strip_suffix("[]")
            .map_or((name, FormFieldKind::Plain), |base| {
                (base, FormFieldKind::Bracketed)
            });
        let field = fields
            .entry(name)
            .or_insert_with(|| QueryFieldDeserializer::new(name, Vec::new()));
        field.form = Some(kind);
        field.values.push(value);
    }
    T::deserialize(de::value::MapDeserializer::new(fields.into_iter())).map_err(|error| {
        FormExtractError {
            kind: FormExtractErrorKind::Validation(Box::new(error.into_validation_errors("body"))),
        }
    })
}

/// Extract the text model in a multipart route alongside separately bound files.
#[doc(hidden)]
pub trait MultipartTextFields: FromRequest {
    fn from_multipart(
        form: &multipart::MultipartForm,
        file_names: &[&str],
    ) -> Result<Self, Self::Error>;
}

impl<T: DeserializeOwned + Send + Sync + 'static> MultipartTextFields for Form<T> {
    fn from_multipart(
        form: &multipart::MultipartForm,
        file_names: &[&str],
    ) -> Result<Self, Self::Error> {
        let text = form
            .parts()
            .iter()
            .filter(|part| part.is_field() && !file_names.contains(&part.name.as_str()));
        let mut text_bytes = 0usize;
        deserialize_form_fields(text.map(|part| {
            text_bytes = text_bytes
                .saturating_add(part.name.len())
                .saturating_add(part.size());
            if text_bytes > DEFAULT_JSON_LIMIT {
                return Err(FormExtractError::payload_too_large(
                    text_bytes,
                    DEFAULT_JSON_LIMIT,
                ));
            }
            std::str::from_utf8(&part.data)
                .map(|value| (part.name.as_str(), value))
                .map_err(|_| {
                    FormExtractError::read_error(format!(
                        "Invalid UTF-8 in multipart field '{}'",
                        part.name
                    ))
                })
        }))
        .map(Form)
    }
}

type FormValueMap = std::collections::BTreeMap<String, Vec<String>>;

/// The shared form text fields for a generated route. Both encodings reuse the
/// form model parser, including its size limit and bracketed-key normalization.
#[doc(hidden)]
pub struct NamedFormFields {
    values: FormValueMap,
    file_names: std::collections::BTreeSet<String>,
}

impl NamedFormFields {
    pub async fn read(ctx: &RequestContext, req: &mut Request) -> Result<Self, FormExtractError> {
        let form = Form::<FormValueMap>::from_request_optional(ctx, req).await?;
        Ok(Self {
            values: form.map_or_else(FormValueMap::new, Form::into_inner),
            file_names: Default::default(),
        })
    }

    pub fn from_multipart(
        form: &multipart::MultipartForm,
        upload_names: &[&str],
    ) -> Result<Self, FormExtractError> {
        let values = Form::<FormValueMap>::from_multipart(form, upload_names)?.into_inner();
        let file_names = form.parts().iter().filter(|part| !part.is_field())
            .map(|part| part.name.clone()).collect();
        Ok(Self { values, file_names })
    }

    pub fn optional<T: DeserializeOwned>(&mut self, name: &str) -> Result<Option<T>, FormExtractError> {
        if self.file_names.contains(name) {
            return Err(FormExtractError {
                kind: FormExtractErrorKind::Validation(Box::new(ValidationErrors::single(
                    ValidationError::type_error(crate::error::loc::body_field(name), "string")
                        .with_msg("Expected a text form field, received an uploaded file"),
                ))),
            });
        }
        let Some(values) = self.values.remove(name) else {
            return Ok(None);
        };
        let mut field = QueryFieldDeserializer::new(name, values.iter().map(String::as_str).collect());
        field.form = Some(FormFieldKind::Plain);
        T::deserialize(field).map(Some).map_err(|error| {
            let error = match error {
                QueryExtractError::DeserializeError { message } => QueryExtractError::InvalidValue {
                    name: name.to_owned(),
                    value: values.last().cloned().unwrap_or_default(),
                    expected: std::any::type_name::<T>(),
                    message,
                },
                error => error,
            };
            FormExtractError {
                kind: FormExtractErrorKind::Validation(Box::new(error.into_validation_errors("body"))),
            }
        })
    }

    pub fn required<T: DeserializeOwned>(&mut self, name: &str) -> Result<T, FormExtractError> {
        self.optional(name)?.ok_or_else(|| FormExtractError {
            kind: FormExtractErrorKind::Validation(Box::new(
                QueryExtractError::MissingParam { name: name.to_owned() }.into_validation_errors("body"),
            )),
        })
    }
}

async fn optional_form_present(
    ctx: &RequestContext,
    req: &mut Request,
) -> Result<bool, FormExtractError> {
    body_read_checkpoint(ctx).map_err(FormExtractError::from)?;
    // Absence may skip media selection, but cannot hide ambiguous or malformed
    // metadata that another layer could interpret differently.
    content_type_header(req).map_err(|error| FormExtractError {
        kind: FormExtractErrorKind::InvalidContentType(error.to_string()),
    })?;
    let limit = DEFAULT_JSON_LIMIT.min(ctx.max_body_size());
    if let Some(bytes) = req
        .buffered_body()
        .map_err(|()| FormExtractError::from(unfinished_buffered_body()))?
    {
        if bytes.len() > limit {
            return Err(FormExtractError::payload_too_large(bytes.len(), limit));
        }
        return Ok(!bytes.is_empty());
    }
    // Preserve the unfinished state while probing optional form input, too.
    // A nonempty prefix restores the stream before normal form extraction;
    // only successful EOF can mark absent input as reusable.
    let body = req.begin_buffering_body();
    let present = probe_body_present(ctx, req, body, limit)
        .await
        .map_err(|error| match error {
            BodyReadError::Stream(RequestBodyStreamError::TooLarge { received, .. }) => {
                FormExtractError::payload_too_large(received, limit)
            }
            other => FormExtractError::from(other),
        })?;
    // An EOF stream can trigger cancellation while its owned reader is dropped.
    body_read_checkpoint(ctx).map_err(FormExtractError::from)?;
    if !present {
        req.complete_buffering_body(Vec::new());
    }
    Ok(present)
}

impl<T> FromRequest for Form<T>
where
    T: serde::de::DeserializeOwned + Send + Sync + 'static,
{
    type Error = FormExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn body_media_type() -> Option<&'static str> {
        Some("application/x-www-form-urlencoded")
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        if !optional_form_present(ctx, req).await? {
            return Ok(None);
        }
        Self::from_request(ctx, req).await.map(Some)
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        body_read_checkpoint(ctx).map_err(FormExtractError::from)?;
        let content_type = content_type_header(req).map_err(|error| FormExtractError {
            kind: FormExtractErrorKind::InvalidContentType(error.to_string()),
        })?;
        let is_form = content_type
            .as_ref()
            .is_some_and(|media_type| media_type.matches("application", "x-www-form-urlencoded"));

        if !is_form {
            return Err(FormExtractError::wrong_content_type(
                req.headers()
                    .get_all("content-type")
                    .next()
                    .map(|value| String::from_utf8_lossy(value).into_owned()),
            ));
        }

        // Read body
        let limit = DEFAULT_JSON_LIMIT.min(ctx.max_body_size());
        let body = shared_body_limited(ctx, req, limit)
            .await
            .map_err(|e| match e {
                BodyReadError::Stream(RequestBodyStreamError::TooLarge { received, .. }) => {
                    FormExtractError::payload_too_large(received, limit)
                }
                other => FormExtractError::from(other),
            })?;
        body_read_checkpoint(ctx).map_err(FormExtractError::from)?;
        let body_str = std::str::from_utf8(body)
            .map_err(|e| FormExtractError::read_error(format!("Invalid UTF-8: {}", e)))?;

        deserialize_form(body_str).map(Form)
    }
}

/// Multiple header values extractor.
///
/// Extracts every field occurrence in wire order, using a [`HeaderName`] marker.
/// Commas inside one field value are preserved; this extractor does not parse
/// field-specific comma-separated list syntax.
///
/// At least one occurrence is required. `Option<HeaderValues<T, N>>` returns
/// `None` only when the header is absent. Invalid supplied occurrences produce
/// a 422 error whose location includes their zero-based occurrence index.
#[derive(Debug, Clone)]
pub struct HeaderValues<T, N> {
    /// All extracted header values.
    pub values: Vec<T>,
    _marker: std::marker::PhantomData<N>,
}

impl<T, N> HeaderValues<T, N> {
    /// Create a new header values wrapper.
    #[must_use]
    pub fn new(values: Vec<T>) -> Self {
        Self {
            values,
            _marker: std::marker::PhantomData,
        }
    }

    /// Returns true if no values were extracted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns the number of values.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Consume the wrapper and return all extracted values.
    #[must_use]
    pub fn into_inner(self) -> Vec<T> {
        self.values
    }
}

impl<T, N> Deref for HeaderValues<T, N> {
    type Target = Vec<T>;

    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

/// A missing or malformed repeated header field.
#[derive(Debug)]
pub enum HeaderValuesExtractError {
    /// No field occurrence was supplied.
    MissingHeader {
        /// Expected header name.
        name: String,
    },
    /// An occurrence is not valid UTF-8 text.
    InvalidUtf8 {
        /// Expected header name.
        name: String,
        /// Zero-based occurrence index.
        index: usize,
        /// Original bytes, preserved in the validation error input.
        value: Vec<u8>,
    },
    /// A text occurrence cannot be converted to the requested type.
    ParseError {
        /// Expected header name.
        name: String,
        /// Zero-based occurrence index.
        index: usize,
        /// Original field value.
        value: String,
        /// Requested value type.
        expected: &'static str,
        /// Conversion failure explanation.
        message: String,
    },
}

impl HeaderValuesExtractError {
    /// Convert this typed rejection into its indexed 422 validation payload.
    #[must_use]
    pub fn into_validation_errors(self) -> ValidationErrors {
        let error = match self {
            Self::MissingHeader { name } => {
                ValidationError::missing(crate::error::loc::header(&name))
                    .with_msg(format!("Missing required header: {name}"))
            }
            Self::InvalidUtf8 { name, index, value } => {
                let mut location = crate::error::loc::header(&name);
                location.push(crate::error::LocItem::index(index));
                ValidationError::type_error(location, "string")
                    .with_msg(format!(
                        "Header '{name}' occurrence {index} contains invalid UTF-8"
                    ))
                    .with_input(serde_json::json!(value))
            }
            Self::ParseError {
                name,
                index,
                value,
                expected,
                message,
            } => {
                let mut location = crate::error::loc::header(&name);
                location.push(crate::error::LocItem::index(index));
                ValidationError::type_error(location, expected)
                    .with_msg(format!("Failed to parse as {expected}: {message}"))
                    .with_input(serde_json::Value::String(value))
            }
        };
        ValidationErrors::single(error)
    }
}

impl fmt::Display for HeaderValuesExtractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHeader { name } => write!(formatter, "Missing required header: {name}"),
            Self::InvalidUtf8 { name, index, .. } => {
                write!(
                    formatter,
                    "Header '{name}' occurrence {index} contains invalid UTF-8"
                )
            }
            Self::ParseError {
                name,
                index,
                expected,
                message,
                ..
            } => write!(
                formatter,
                "Failed to parse header '{name}' occurrence {index} as {expected}: {message}"
            ),
        }
    }
}

impl std::error::Error for HeaderValuesExtractError {}

impl IntoResponse for HeaderValuesExtractError {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        Ok(HeaderValuesExtractError::into_validation_errors(self))
    }

    fn into_response(self) -> crate::response::Response {
        self.into_validation_errors().into_response()
    }
}

impl<T, N> FromRequest for HeaderValues<T, N>
where
    T: FromHeaderValue + Send + Sync + 'static,
    N: HeaderName + Send + Sync + 'static,
{
    type Error = HeaderValuesExtractError;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn is_missing(error: &Self::Error) -> bool {
        matches!(error, HeaderValuesExtractError::MissingHeader { .. })
    }

    fn validation_location() -> Vec<crate::error::LocItem> {
        crate::error::loc::header(N::NAME)
    }

    async fn from_request(_ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        let mut values = Vec::new();
        for (index, bytes) in req.headers().get_all(N::NAME).enumerate() {
            let text =
                std::str::from_utf8(bytes).map_err(|_| HeaderValuesExtractError::InvalidUtf8 {
                    name: N::NAME.to_string(),
                    index,
                    value: bytes.to_vec(),
                })?;
            let value = T::from_header_value(text).map_err(|message| {
                HeaderValuesExtractError::ParseError {
                    name: N::NAME.to_string(),
                    index,
                    value: text.to_string(),
                    expected: T::type_name(),
                    message,
                }
            })?;
            values.push(value);
        }
        if values.is_empty() {
            return Err(HeaderValuesExtractError::MissingHeader {
                name: N::NAME.to_string(),
            });
        }
        Ok(Self::new(values))
    }
}

#[cfg(test)]
mod header_values_tests {
    use super::*;
    use crate::request::Method;

    #[derive(Debug)]
    struct Tags;

    impl HeaderName for Tags {
        const NAME: &'static str = "X-Tag";
    }

    fn context() -> RequestContext {
        RequestContext::new(asupersync::Cx::for_testing(), 1)
    }

    fn payload(error: HeaderValuesExtractError) -> serde_json::Value {
        let response = error.into_response();
        assert_eq!(response.status().as_u16(), 422);
        let (_, _, body) = response.into_parts();
        let crate::response::ResponseBody::Bytes(body) = body else {
            panic!("validation errors must be JSON bytes");
        };
        serde_json::from_slice(&body).unwrap()
    }

    #[test]
    fn repeated_headers_preserve_order_commas_empty_values_and_scalar_controls() {
        let ctx = context();
        let mut request = Request::new(Method::Get, "/");
        for (name, value) in [("x-tag", "first, second"), ("X-TAG", ""), ("X-Tag", "last")] {
            request
                .headers_mut()
                .append(name, value.as_bytes().to_vec());
        }
        let values = futures_executor::block_on(HeaderValues::<String, Tags>::from_request(
            &ctx,
            &mut request,
        ))
        .unwrap();
        assert_eq!(values.into_inner(), ["first, second", "", "last"]);
        let single = futures_executor::block_on(NamedHeader::<String, Tags>::from_request(
            &ctx,
            &mut request,
        ))
        .unwrap();
        assert_eq!(single.value, "last");

        let mut joined = Request::new(Method::Get, "/");
        joined
            .headers_mut()
            .append_with_separator("X-Tag", b"10".to_vec(), b", ");
        joined
            .headers_mut()
            .append_with_separator("x-tag", b"20".to_vec(), b", ");
        let values =
            futures_executor::block_on(HeaderValues::<u32, Tags>::from_request(&ctx, &mut joined))
                .unwrap();
        assert_eq!(values.values, [10, 20]);
        assert_eq!(joined.headers().get("x-tag"), Some(b"10, 20".as_slice()));
    }

    #[test]
    fn optional_repeated_headers_distinguish_absence_from_invalid_occurrences() {
        let ctx = context();
        let mut request = Request::new(Method::Get, "/");
        let missing =
            futures_executor::block_on(HeaderValues::<u32, Tags>::from_request(&ctx, &mut request))
                .unwrap_err();
        assert_eq!(
            payload(missing)["detail"][0]["loc"],
            serde_json::json!(["header", "X-Tag"])
        );
        assert!(
            futures_executor::block_on(Option::<HeaderValues<u32, Tags>>::from_request(
                &ctx,
                &mut request,
            ))
            .unwrap()
            .is_none()
        );

        request.headers_mut().append("x-tag", b"7".to_vec());
        request
            .headers_mut()
            .append("X-Tag", b"invalid, value".to_vec());
        let error = futures_executor::block_on(Option::<HeaderValues<u32, Tags>>::from_request(
            &ctx,
            &mut request,
        ))
        .unwrap_err();
        assert!(matches!(
            &error,
            HeaderValuesExtractError::ParseError { index: 1, .. }
        ));
        let payload = payload(error);
        assert_eq!(
            payload["detail"][0]["loc"],
            serde_json::json!(["header", "X-Tag", 1])
        );
        assert_eq!(payload["detail"][0]["input"], "invalid, value");
    }

    #[test]
    fn malformed_later_occurrence_preserves_utf8_bytes_and_index() {
        let ctx = context();
        let mut request = Request::new(Method::Get, "/");
        request.headers_mut().append("x-tag", b"valid".to_vec());
        request.headers_mut().append("x-tag", vec![0xff, 0xfe]);
        let error = futures_executor::block_on(Option::<HeaderValues<String, Tags>>::from_request(
            &ctx,
            &mut request,
        ))
        .unwrap_err();
        let payload = payload(error);
        assert_eq!(
            payload["detail"][0]["loc"],
            serde_json::json!(["header", "X-Tag", 1])
        );
        assert_eq!(payload["detail"][0]["input"], serde_json::json!([255, 254]));
    }
}

// ============================================================================
// Validated Extractor Wrapper
// ============================================================================

/// Validated extractor wrapper.
///
/// Wraps any extractor and runs validation after extraction.
/// Use this with types that implement the [`Validate`] trait.
///
/// # Error Responses
///
/// - If extraction fails, returns the inner extractor's error response
/// - If validation fails, returns **422 Unprocessable Entity** with validation errors
///
/// # Example
///
/// ```ignore
/// use fastapi_core::extract::{Json, Valid};
/// use fastapi_core::validation::Validate;
/// use fastapi_macros::Validate;
/// use serde::Deserialize;
///
/// #[derive(Deserialize, Validate)]
/// struct CreateUser {
///     #[validate(email)]
///     email: String,
///     #[validate(length(min = 3, max = 50))]
///     username: String,
/// }
///
/// async fn create_user(Valid(Json(user)): Valid<Json<CreateUser>>) -> impl IntoResponse {
///     format!("Created user: {}", user.username)
/// }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct Valid<T>(pub T);

impl<T> Valid<T> {
    /// Unwrap the inner value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for Valid<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Valid<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Error returned when validated extraction fails.
#[derive(Debug)]
pub enum ValidExtractError<E> {
    /// Inner extraction failed.
    Extract(E),
    /// Validation failed.
    Validation(Box<ValidationErrors>),
}

impl<E: std::fmt::Display> std::fmt::Display for ValidExtractError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Extract(e) => write!(f, "Extraction failed: {e}"),
            Self::Validation(e) => write!(f, "{e}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for ValidExtractError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Extract(e) => Some(e),
            Self::Validation(e) => Some(&**e),
        }
    }
}

impl<E: IntoResponse> IntoResponse for ValidExtractError<E> {
    fn into_validation_errors(self) -> Result<ValidationErrors, Self> {
        match self {
            Self::Extract(error) => error.into_validation_errors().map_err(Self::Extract),
            Self::Validation(errors) => Ok(*errors),
        }
    }

    fn into_response(self) -> crate::response::Response {
        match self {
            Self::Extract(e) => e.into_response(),
            Self::Validation(e) => (*e).into_response(),
        }
    }
}

/// Trait for types that can be validated after extraction.
///
/// This is a re-export convenience trait. For types implementing
/// validation via the derive macro, use `#[derive(Validate)]`.
pub use crate::validation::Validate;

impl<T> FromRequest for Valid<T>
where
    T: FromRequest,
    T::Error: IntoResponse,
    <T as Deref>::Target: Validate,
    T: Deref,
{
    type Error = ValidExtractError<T::Error>;
    const HAS_VALIDATION_RESPONSE: bool = true;

    fn body_media_type() -> Option<&'static str> {
        T::body_media_type()
    }

    fn json_body_contract() -> Option<json_body::JsonBodyContract<Self>> {
        T::json_body_contract().map(json_body::JsonBodyContract::validated)
    }

    fn register_dependency_inputs(entry: crate::RouteEntry) -> crate::RouteEntry {
        T::register_dependency_inputs(entry)
    }

    fn is_missing(error: &Self::Error) -> bool {
        matches!(error, ValidExtractError::Extract(error) if T::is_missing(error))
    }

    async fn from_request_optional(
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<Option<Self>, Self::Error> {
        T::from_request_optional(ctx, req)
            .await
            .map_err(ValidExtractError::Extract)?
            .map(Self::validate_value)
            .transpose()
    }

    fn security_metadata() -> Option<fastapi_openapi::SecurityMetadata> {
        T::security_metadata()
    }

    fn security_metadata_with_state(
        state: &crate::app::StateContainer,
    ) -> Option<fastapi_openapi::SecurityMetadata> {
        T::security_metadata_with_state(state)
    }

    fn validation_location() -> Vec<crate::error::LocItem> {
        T::validation_location()
    }

    async fn from_request(ctx: &RequestContext, req: &mut Request) -> Result<Self, Self::Error> {
        // First, extract the inner value
        let inner = T::from_request(ctx, req)
            .await
            .map_err(ValidExtractError::Extract)?;

        Self::validate_value(inner)
    }
}

impl<T> Valid<T>
where
    T: FromRequest + Deref,
    T::Target: Validate,
{
    fn validate_value(inner: T) -> Result<Self, ValidExtractError<T::Error>> {
        inner.validate().map_err(|mut errors| {
            let prefix = T::validation_location();
            for error in &mut errors.errors {
                let mut location = prefix.clone();
                let relative =
                    if error.loc.first().and_then(crate::error::LocItem::as_str) == Some("body") {
                        &error.loc[1..]
                    } else {
                        &error.loc[..]
                    };
                location.extend_from_slice(relative);
                error.loc = location;
            }
            ValidExtractError::Validation(errors)
        })?;

        Ok(Valid(inner))
    }
}

impl<T> MultipartTextFields for Valid<T>
where
    T: MultipartTextFields + Deref,
    T::Target: Validate,
{
    fn from_multipart(
        form: &multipart::MultipartForm,
        file_names: &[&str],
    ) -> Result<Self, Self::Error> {
        let value = T::from_multipart(form, file_names).map_err(ValidExtractError::Extract)?;
        Self::validate_value(value)
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;
    use crate::request::Method;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    #[test]
    fn snake_to_header_case_simple() {
        assert_eq!(snake_to_header_case("authorization"), "Authorization");
        assert_eq!(snake_to_header_case("content_type"), "Content-Type");
        assert_eq!(snake_to_header_case("x_request_id"), "X-Request-Id");
        assert_eq!(snake_to_header_case("accept"), "Accept");
    }

    #[test]
    fn snake_to_header_case_edge_cases() {
        assert_eq!(snake_to_header_case(""), "");
        assert_eq!(snake_to_header_case("a"), "A");
        assert_eq!(snake_to_header_case("a_b_c"), "A-B-C");
    }

    #[test]
    fn header_deref() {
        let header = Header::new("test", "value".to_string());
        assert_eq!(*header, "value");
    }

    #[test]
    fn header_into_inner() {
        let header = Header::new("test", 42i32);
        assert_eq!(header.into_inner(), 42);
    }

    #[test]
    fn from_header_value_string() {
        let result = String::from_header_value("test value");
        assert_eq!(result.unwrap(), "test value");
    }

    #[test]
    fn from_header_value_i32() {
        assert_eq!(i32::from_header_value("42").unwrap(), 42);
        assert_eq!(i32::from_header_value("-1").unwrap(), -1);
        assert!(i32::from_header_value("abc").is_err());
    }

    #[test]
    fn from_header_value_bool() {
        assert!(bool::from_header_value("true").unwrap());
        assert!(bool::from_header_value("1").unwrap());
        assert!(bool::from_header_value("yes").unwrap());
        assert!(!bool::from_header_value("false").unwrap());
        assert!(!bool::from_header_value("0").unwrap());
        assert!(!bool::from_header_value("no").unwrap());
        assert!(bool::from_header_value("maybe").is_err());
    }

    #[test]
    fn named_header_extract_success() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.headers_mut()
            .insert("authorization", b"Bearer token123".to_vec());

        let result = futures_executor::block_on(
            NamedHeader::<String, Authorization>::from_request(&ctx, &mut req),
        );
        let header = result.unwrap();
        assert_eq!(header.value, "Bearer token123");
    }

    #[test]
    fn named_header_extract_i32() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.headers_mut().insert("x-request-id", b"12345".to_vec());

        let result = futures_executor::block_on(NamedHeader::<i32, XRequestId>::from_request(
            &ctx, &mut req,
        ));
        let header = result.unwrap();
        assert_eq!(header.value, 12345);
    }

    #[test]
    fn named_header_missing() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        // Don't insert the header

        let result = futures_executor::block_on(
            NamedHeader::<String, Authorization>::from_request(&ctx, &mut req),
        );
        assert!(matches!(
            result,
            Err(HeaderExtractError::MissingHeader { .. })
        ));
    }

    #[test]
    fn named_header_parse_error() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.headers_mut()
            .insert("x-request-id", b"not-a-number".to_vec());

        let result = futures_executor::block_on(NamedHeader::<i32, XRequestId>::from_request(
            &ctx, &mut req,
        ));
        assert!(matches!(result, Err(HeaderExtractError::ParseError { .. })));
    }

    #[test]
    fn header_error_display() {
        let err = HeaderExtractError::MissingHeader {
            name: "Authorization".to_string(),
        };
        assert!(err.to_string().contains("Authorization"));

        let err = HeaderExtractError::ParseError {
            name: "X-Count".to_string(),
            value: "abc".to_string(),
            expected: "i32",
            message: "invalid digit".to_string(),
        };
        assert!(err.to_string().contains("X-Count"));
        assert!(err.to_string().contains("abc"));
    }

    #[test]
    fn optional_header_some() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.headers_mut()
            .insert("authorization", b"Bearer token".to_vec());

        let result = futures_executor::block_on(
            Option::<NamedHeader<String, Authorization>>::from_request(&ctx, &mut req),
        );
        let opt = result.unwrap();
        assert!(opt.is_some());
        assert_eq!(opt.unwrap().value, "Bearer token");
    }

    #[test]
    fn optional_header_none() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        // Don't insert the header

        let result = futures_executor::block_on(
            Option::<NamedHeader<String, Authorization>>::from_request(&ctx, &mut req),
        );
        let opt = result.unwrap();
        assert!(opt.is_none());
    }
}

#[cfg(test)]
mod oauth2_tests {
    use super::*;
    use crate::request::Method;
    use crate::response::IntoResponse;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    #[test]
    fn oauth2_extract_valid_bearer_token() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/protected");
        req.headers_mut()
            .insert("authorization", b"Bearer mytoken123".to_vec());

        let result = futures_executor::block_on(OAuth2PasswordBearer::from_request(&ctx, &mut req));
        let bearer = result.unwrap();
        assert_eq!(bearer.token(), "mytoken123");
        assert_eq!(&*bearer, "mytoken123"); // Test Deref
    }

    #[test]
    fn oauth2_extract_bearer_lowercase() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/protected");
        req.headers_mut()
            .insert("authorization", b"bearer lowercase_token".to_vec());

        let result = futures_executor::block_on(OAuth2PasswordBearer::from_request(&ctx, &mut req));
        let bearer = result.unwrap();
        assert_eq!(bearer.token(), "lowercase_token");
    }

    #[test]
    fn oauth2_missing_header() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/protected");
        // No authorization header

        let result = futures_executor::block_on(OAuth2PasswordBearer::from_request(&ctx, &mut req));
        let err = result.unwrap_err();
        assert_eq!(err.kind, OAuth2BearerErrorKind::MissingHeader);
    }

    #[test]
    fn oauth2_wrong_scheme() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/protected");
        req.headers_mut()
            .insert("authorization", b"Basic dXNlcjpwYXNz".to_vec());

        let result = futures_executor::block_on(OAuth2PasswordBearer::from_request(&ctx, &mut req));
        let err = result.unwrap_err();
        assert_eq!(err.kind, OAuth2BearerErrorKind::InvalidScheme);
    }

    #[test]
    fn oauth2_empty_token() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/protected");
        req.headers_mut()
            .insert("authorization", b"Bearer ".to_vec());

        let result = futures_executor::block_on(OAuth2PasswordBearer::from_request(&ctx, &mut req));
        let err = result.unwrap_err();
        assert_eq!(err.kind, OAuth2BearerErrorKind::EmptyToken);
    }

    #[test]
    fn oauth2_whitespace_only_token() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/protected");
        req.headers_mut()
            .insert("authorization", b"Bearer    ".to_vec());

        let result = futures_executor::block_on(OAuth2PasswordBearer::from_request(&ctx, &mut req));
        let err = result.unwrap_err();
        assert_eq!(err.kind, OAuth2BearerErrorKind::EmptyToken);
    }

    #[test]
    fn oauth2_token_with_spaces_trimmed() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/protected");
        req.headers_mut()
            .insert("authorization", b"Bearer  spaced_token  ".to_vec());

        let result = futures_executor::block_on(OAuth2PasswordBearer::from_request(&ctx, &mut req));
        let bearer = result.unwrap();
        assert_eq!(bearer.token(), "spaced_token");
    }

    #[test]
    fn oauth2_optional_extraction_some() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/maybe-protected");
        req.headers_mut()
            .insert("authorization", b"Bearer optional_token".to_vec());

        let result = futures_executor::block_on(Option::<OAuth2PasswordBearer>::from_request(
            &ctx, &mut req,
        ));
        let opt = result.unwrap();
        assert!(opt.is_some());
        assert_eq!(opt.unwrap().token(), "optional_token");
    }

    #[test]
    fn oauth2_optional_extraction_none() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/api/maybe-protected");
        // No authorization header

        let result = futures_executor::block_on(Option::<OAuth2PasswordBearer>::from_request(
            &ctx, &mut req,
        ));
        let opt = result.unwrap();
        assert!(opt.is_none());
    }

    #[test]
    fn oauth2_error_response_401() {
        let err = OAuth2BearerError::missing_header();
        let response = err.into_response();
        assert_eq!(response.status().as_u16(), 401);
    }

    #[test]
    fn oauth2_error_response_has_www_authenticate() {
        let err = OAuth2BearerError::missing_header();
        let response = err.into_response();

        let www_auth = response
            .headers()
            .iter()
            .find(|(name, _)| name == "www-authenticate")
            .map(|(_, value)| String::from_utf8_lossy(value).to_string());

        assert_eq!(www_auth, Some("Bearer".to_string()));
    }

    #[test]
    fn oauth2_error_display() {
        assert!(
            OAuth2BearerError::missing_header()
                .to_string()
                .contains("Missing")
        );
        assert!(
            OAuth2BearerError::invalid_scheme()
                .to_string()
                .contains("Bearer")
        );
        assert!(
            OAuth2BearerError::empty_token()
                .to_string()
                .contains("empty")
        );
    }

    #[test]
    fn oauth2_config_builder() {
        let config = OAuth2PasswordBearerConfig::new("/auth/token")
            .with_refresh_url("/auth/refresh")
            .with_scope("read", "Read access")
            .with_scope("write", "Write access")
            .with_scheme_name("MyOAuth2")
            .with_description("Custom OAuth2 scheme")
            .with_auto_error(false);

        assert_eq!(config.token_url, "/auth/token");
        assert_eq!(config.refresh_url, Some("/auth/refresh".to_string()));
        assert_eq!(config.scopes.len(), 2);
        assert_eq!(config.scopes.get("read"), Some(&"Read access".to_string()));
        assert_eq!(config.scheme_name, Some("MyOAuth2".to_string()));
        assert!(!config.auto_error);
    }

    #[test]
    fn oauth2_password_bearer_accessors() {
        let bearer = OAuth2PasswordBearer::new("test_token");
        assert_eq!(bearer.token(), "test_token");
        assert_eq!(bearer.into_token(), "test_token");
    }

    fn identity_request(header: Option<&[u8]>) -> Request {
        let mut request = Request::new(Method::Get, "/identity");
        if let Some(header) = header {
            request
                .headers_mut()
                .insert("authorization", header.to_vec());
        }
        request
    }

    #[test]
    fn authorization_code_extraction_preserves_bearer_and_optional_contracts() {
        let ctx = test_context();
        for header in [b"Bearer code-token".as_slice(), b"bearer  code-token  "] {
            let credential =
                futures_executor::block_on(OAuth2AuthorizationCodeBearer::from_request(
                    &ctx,
                    &mut identity_request(Some(header)),
                ))
                .unwrap();
            assert_eq!(credential.token(), "code-token");
            assert_eq!(&*credential, "code-token");
            assert_eq!(credential.into_token(), "code-token");
        }
        for header in [None, Some(b"Basic dXNlcjpwYXNz".as_slice())] {
            assert!(
                futures_executor::block_on(Option::<OAuth2AuthorizationCodeBearer>::from_request(
                    &ctx,
                    &mut identity_request(header),
                ))
                .unwrap()
                .is_none()
            );
        }
        let oversized = format!("Bearer {}", "x".repeat(8193));
        for header in [b"".as_slice(), b"Bearer", &[0xff], oversized.as_bytes()] {
            let error =
                futures_executor::block_on(Option::<OAuth2AuthorizationCodeBearer>::from_request(
                    &ctx,
                    &mut identity_request(Some(header)),
                ))
                .unwrap_err();
            assert!(!OAuth2AuthorizationCodeBearer::is_missing(&error));
            let response = error.into_response();
            assert_eq!(response.status().as_u16(), 401);
            assert!(
                response
                    .headers()
                    .iter()
                    .any(|(name, value)| { name == "www-authenticate" && value == b"Bearer" })
            );
        }
        let error = futures_executor::block_on(OAuth2AuthorizationCodeBearer::from_request(
            &ctx,
            &mut identity_request(Some(b"Basic dXNlcjpwYXNz")),
        ))
        .unwrap_err();
        assert_eq!(error.kind, OAuth2BearerErrorKind::InvalidScheme);
    }

    #[test]
    fn openid_connect_preserves_the_complete_authorization_header() {
        let ctx = test_context();
        for header in [
            "Bearer token",
            "Basic dXNlcjpwYXNz",
            "Custom  opaque credential  ",
        ] {
            let credential = futures_executor::block_on(OpenIdConnect::from_request(
                &ctx,
                &mut identity_request(Some(header.as_bytes())),
            ))
            .unwrap();
            assert_eq!(credential.authorization(), header);
            assert_eq!(&*credential, header);
            assert_eq!(credential.into_authorization(), header);
        }
        let maximum = "x".repeat(8192);
        let credential = futures_executor::block_on(OpenIdConnect::from_request(
            &ctx,
            &mut identity_request(Some(maximum.as_bytes())),
        ))
        .unwrap();
        assert_eq!(credential.authorization(), maximum);
    }

    #[test]
    fn optional_openid_connect_keeps_present_header_errors() {
        let ctx = test_context();
        assert!(
            futures_executor::block_on(Option::<OpenIdConnect>::from_request(
                &ctx,
                &mut identity_request(None),
            ))
            .unwrap()
            .is_none()
        );
        let missing = futures_executor::block_on(OpenIdConnect::from_request(
            &ctx,
            &mut identity_request(None),
        ))
        .unwrap_err();
        assert!(OpenIdConnect::is_missing(&missing));
        let oversized = vec![b'x'; 8193];
        for (header, expected) in [
            (b"".as_slice(), OpenIdConnectError::EmptyHeader),
            (&[0xff], OpenIdConnectError::InvalidUtf8),
            (oversized.as_slice(), OpenIdConnectError::HeaderTooLong),
        ] {
            let error = futures_executor::block_on(Option::<OpenIdConnect>::from_request(
                &ctx,
                &mut identity_request(Some(header)),
            ))
            .unwrap_err();
            assert_eq!(error, expected);
            assert!(!OpenIdConnect::is_missing(&error));
            let response = error.into_response();
            assert_eq!(response.status().as_u16(), 401);
            assert!(
                response
                    .headers()
                    .iter()
                    .any(|(name, value)| { name == "www-authenticate" && value == b"Bearer" })
            );
        }
    }

    #[test]
    fn identity_credential_debug_output_redacts_secrets() {
        let bearer = OAuth2AuthorizationCodeBearer::new("private-code-token");
        let openid = OpenIdConnect::new("Bearer private-id-token");
        assert!(!format!("{bearer:?}").contains("private-code-token"));
        assert!(!format!("{openid:?}").contains("private-id-token"));
        assert!(format!("{bearer:?}").contains("[REDACTED]"));
        assert!(format!("{openid:?}").contains("[REDACTED]"));
    }

    fn password_form_request(body: Body) -> Request {
        let mut req = Request::new(Method::Post, "/token");
        req.headers_mut().insert(
            "content-type",
            b"application/x-www-form-urlencoded; charset=utf-8".to_vec(),
        );
        req.set_body(body);
        req
    }

    async fn extract_password_form(
        strict: bool,
        ctx: &RequestContext,
        req: &mut Request,
    ) -> Result<(), FormExtractError> {
        if strict {
            OAuth2PasswordRequestFormStrict::from_request(ctx, req)
                .await
                .map(|_| ())
        } else {
            OAuth2PasswordRequestForm::from_request(ctx, req)
                .await
                .map(|_| ())
        }
    }

    fn password_form_validation(error: FormExtractError) -> serde_json::Value {
        let response = error.into_response();
        assert_eq!(
            response.status(),
            crate::response::StatusCode::UNPROCESSABLE_ENTITY
        );
        let crate::response::ResponseBody::Bytes(body) = response.body_ref() else {
            panic!("expected JSON validation response");
        };
        serde_json::from_slice(body).unwrap()
    }

    #[test]
    fn oauth2_password_form_defaults_and_required_credentials() {
        let ctx = test_context();
        let mut req =
            password_form_request(Body::Bytes(b"username=alice&password=secret".to_vec()));
        let form =
            futures_executor::block_on(OAuth2PasswordRequestForm::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(form.username, "alice");
        assert_eq!(form.password, "secret");
        assert_eq!(form.grant_type, None);
        assert!(form.scopes.is_empty());
        assert_eq!(form.client_id, None);
        assert_eq!(form.client_secret, None);
        assert!(matches!(req.take_body(), Body::Empty));

        for (body, fields) in [
            ("password=private", vec!["username"]),
            ("username=alice", vec!["password"]),
            ("grant_type=password", vec!["username", "password"]),
        ] {
            let mut req = password_form_request(Body::Bytes(body.as_bytes().to_vec()));
            let error =
                futures_executor::block_on(OAuth2PasswordRequestForm::from_request(&ctx, &mut req))
                    .unwrap_err();
            let value = password_form_validation(error);
            let details = value["detail"].as_array().unwrap();
            assert_eq!(details.len(), fields.len());
            for (detail, field) in details.iter().zip(fields) {
                assert_eq!(detail["type"], "missing");
                assert_eq!(detail["loc"], serde_json::json!(["body", field]));
            }
            assert!(!value.to_string().contains("private"));
        }
    }

    #[test]
    fn oauth2_password_form_decodes_streamed_credentials_once_and_splits_scopes() {
        let wire = "grant_type=password&username=first&username=alice%2Bbob&password=p%2B%26%3D%252B&scope=read%3Aitems++write%3Aitems%09read%3Aitems%0Aadmin%E2%80%83final&client_id=client%2Bid&client_secret=s%2B%26%3D%2526";
        let split = wire.find("%2B").unwrap() + 2;
        let mut req = password_form_request(Body::streaming(asupersync::stream::iter(vec![
            Ok(wire.as_bytes()[..split].to_vec()),
            Ok(wire.as_bytes()[split..].to_vec()),
        ])));
        let ctx = test_context();
        let form = futures_executor::block_on(OAuth2PasswordRequestFormStrict::from_request(
            &ctx, &mut req,
        ))
        .unwrap();

        assert_eq!(form.grant_type, "password");
        assert_eq!(form.username, "alice+bob");
        assert_eq!(form.password, "p+&=%2B");
        assert_eq!(
            form.scopes,
            ["read:items", "write:items", "read:items", "admin", "final"]
        );
        assert_eq!(form.client_id.as_deref(), Some("client+id"));
        assert_eq!(form.client_secret.as_deref(), Some("s+&=%26"));
        assert!(matches!(req.take_body(), Body::Empty));
    }

    #[test]
    fn oauth2_strict_password_form_requires_grant_type() {
        let mut req =
            password_form_request(Body::Bytes(b"username=alice&password=secret".to_vec()));
        let error = futures_executor::block_on(OAuth2PasswordRequestFormStrict::from_request(
            &test_context(),
            &mut req,
        ))
        .unwrap_err();
        let value = password_form_validation(error);
        assert_eq!(value["detail"][0]["type"], "missing");
        assert_eq!(
            value["detail"][0]["loc"],
            serde_json::json!(["body", "grant_type"])
        );
        assert!(!value.to_string().contains("secret"));
    }

    #[test]
    fn oauth2_password_forms_reject_non_password_grants_at_the_field() {
        for strict in [false, true] {
            for grant in [
                "",
                "PASSWORD",
                "client_credentials",
                "password123",
                "xpassword",
                "password%20",
                "%20password",
                "password%0A",
                "password%00",
                "password&grant_type=other",
            ] {
                let wire = format!(
                    "username=alice&password=private-password&client_secret=private-client&grant_type={grant}"
                );
                let mut req = password_form_request(Body::Bytes(wire.into_bytes()));
                let error = futures_executor::block_on(extract_password_form(
                    strict,
                    &test_context(),
                    &mut req,
                ))
                .unwrap_err();
                let value = password_form_validation(error);
                assert_eq!(value["detail"][0]["type"], "string_pattern_mismatch");
                assert_eq!(
                    value["detail"][0]["loc"],
                    serde_json::json!(["body", "grant_type"])
                );
                assert_eq!(value["detail"][0]["ctx"]["pattern"], "^password$");
                let serialized = value.to_string();
                assert!(!serialized.contains("private-password"));
                assert!(!serialized.contains("private-client"));
            }

            let mut req = password_form_request(Body::Bytes(
                b"username=alice&password=p&grant_type=other&grant_type=password".to_vec(),
            ));
            futures_executor::block_on(extract_password_form(strict, &test_context(), &mut req))
                .unwrap();
        }
    }

    #[test]
    fn oauth2_password_forms_preserve_form_transport_errors_and_limits() {
        let wire = b"grant_type=password&username=alice&password=private";
        for strict in [false, true] {
            for limit in [wire.len() - 1, wire.len()] {
                for body in [
                    Body::Bytes(wire.to_vec()),
                    Body::streaming(asupersync::stream::iter(vec![
                        Ok(wire[..12].to_vec()),
                        Ok(wire[12..].to_vec()),
                    ])),
                ] {
                    let ctx =
                        RequestContext::with_body_limit(asupersync::Cx::for_testing(), 1, limit);
                    let mut req = password_form_request(body);
                    let result =
                        futures_executor::block_on(extract_password_form(strict, &ctx, &mut req));
                    if limit == wire.len() {
                        result.unwrap();
                    } else {
                        assert_eq!(
                            result.unwrap_err().into_response().status(),
                            crate::response::StatusCode::PAYLOAD_TOO_LARGE
                        );
                    }
                }
            }

            let mut req = password_form_request(Body::Bytes(wire.to_vec()));
            req.headers_mut()
                .insert("content-type", b"application/json".to_vec());
            let error = futures_executor::block_on(extract_password_form(
                strict,
                &test_context(),
                &mut req,
            ))
            .unwrap_err();
            assert_eq!(
                error.into_response().status(),
                crate::response::StatusCode::UNSUPPORTED_MEDIA_TYPE
            );

            for body in [
                Body::Bytes(vec![0xff]),
                Body::streaming(asupersync::stream::iter(vec![
                    Ok(b"username=alice&".to_vec()),
                    Err(RequestBodyStreamError::ConnectionClosed),
                ])),
            ] {
                let mut req = password_form_request(body);
                let error = futures_executor::block_on(extract_password_form(
                    strict,
                    &test_context(),
                    &mut req,
                ))
                .unwrap_err();
                assert_eq!(
                    error.into_response().status(),
                    crate::response::StatusCode::BAD_REQUEST
                );
            }
        }
    }

    #[test]
    fn oauth2_password_forms_release_pending_body_when_extraction_is_dropped() {
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::Poll;

        struct PendingBody(Arc<AtomicBool>);

        impl asupersync::stream::Stream for PendingBody {
            type Item = Result<Vec<u8>, RequestBodyStreamError>;

            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }

        impl Drop for PendingBody {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        for strict in [false, true] {
            let dropped = Arc::new(AtomicBool::new(false));
            let mut req = password_form_request(Body::streaming(PendingBody(Arc::clone(&dropped))));
            let ctx = test_context();
            let mut extraction = Box::pin(extract_password_form(strict, &ctx, &mut req));
            let mut task_cx = Context::from_waker(std::task::Waker::noop());
            assert!(extraction.as_mut().poll(&mut task_cx).is_pending());
            assert!(!dropped.load(Ordering::SeqCst));
            drop(extraction);
            assert!(dropped.load(Ordering::SeqCst));
            assert!(matches!(req.take_body(), Body::Empty));
        }
    }

    #[test]
    fn oauth2_password_form_debug_redacts_both_secrets() {
        let wire = b"grant_type=password&username=alice&password=private-password&client_secret=private-client";
        let ctx = test_context();
        let mut req = password_form_request(Body::Bytes(wire.to_vec()));
        let normal =
            futures_executor::block_on(OAuth2PasswordRequestForm::from_request(&ctx, &mut req))
                .unwrap();
        let mut req = password_form_request(Body::Bytes(wire.to_vec()));
        let strict = futures_executor::block_on(OAuth2PasswordRequestFormStrict::from_request(
            &ctx, &mut req,
        ))
        .unwrap();
        for debug in [
            format!("{normal:?}"),
            format!("{normal:#?}"),
            format!("{strict:?}"),
            format!("{strict:#?}"),
        ] {
            assert!(debug.contains("alice"));
            assert!(debug.contains("[REDACTED]"));
            assert!(!debug.contains("private-password"));
            assert!(!debug.contains("private-client"));
        }
    }

    #[test]
    fn oauth2_password_form_schemas_describe_the_wire_fields() {
        use fastapi_openapi::JsonSchema as _;

        for (schema, strict) in [
            (OAuth2PasswordRequestForm::schema(), false),
            (OAuth2PasswordRequestFormStrict::schema(), true),
        ] {
            let value = serde_json::to_value(schema).unwrap();
            assert_eq!(value["type"], "object");
            assert_eq!(value["properties"]["scope"]["type"], "string");
            assert!(value["properties"].get("scopes").is_none());
            assert_eq!(
                value["properties"]["grant_type"]["enum"],
                serde_json::json!(["password"])
            );
            assert_eq!(value["properties"]["password"]["format"], "password");
            assert_eq!(value["properties"]["client_secret"]["format"], "password");
            assert_eq!(
                value["required"],
                if strict {
                    serde_json::json!(["grant_type", "username", "password"])
                } else {
                    serde_json::json!(["username", "password"])
                }
            );
        }
        assert_eq!(
            OAuth2PasswordRequestForm::schema_name(),
            Some("OAuth2PasswordRequestForm")
        );
        assert_eq!(
            OAuth2PasswordRequestFormStrict::schema_name(),
            Some("OAuth2PasswordRequestFormStrict")
        );
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;
    use crate::request::Method;
    use serde::Deserialize;

    // Helper to create a test context
    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    // Helper to create a request with path params
    fn request_with_params(params: Vec<(&str, &str)>) -> Request {
        let mut req = Request::new(Method::Get, "/test");
        let path_params = PathParams::from_pairs(
            params
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        );
        req.insert_extension(path_params);
        req
    }

    #[derive(Debug)]
    struct ItemId;

    impl PathName for ItemId {
        const NAME: &'static str = "item_id";
    }

    #[test]
    fn named_path_input_ignores_capture_position_and_preserves_rejections() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("tenant", "first"), ("item_id", "42")]);
        let item =
            futures_executor::block_on(PathParam::<u64, ItemId>::from_request(&ctx, &mut req))
                .unwrap();
        assert_eq!(*item, 42);
        assert_eq!(item.into_inner(), 42);

        let mut req = request_with_params(vec![("item_id", "invalid")]);
        let error = futures_executor::block_on(Option::<PathParam<u64, ItemId>>::from_request(
            &ctx, &mut req,
        ))
        .unwrap_err();
        assert!(matches!(error, PathExtractError::InvalidValue { name, .. } if name == "item_id"));

        let mut req = request_with_params(vec![("tenant", "first")]);
        let error = futures_executor::block_on(Option::<PathParam<u64, ItemId>>::from_request(
            &ctx, &mut req,
        ))
        .unwrap_err();
        assert!(matches!(error, PathExtractError::MissingParam { name } if name == "item_id"));
    }

    #[test]
    fn named_path_custom_deserialization_errors_keep_the_capture_location() {
        #[derive(Debug, Deserialize)]
        enum Selection {
            Ready,
        }

        let ctx = test_context();
        let mut req = request_with_params(vec![("item_id", "unknown")]);
        let error = futures_executor::block_on(PathParam::<Selection, ItemId>::from_request(
            &ctx, &mut req,
        ))
        .unwrap_err();
        let errors = error.into_validation_errors().unwrap();
        assert_eq!(errors.errors[0].loc, crate::error::loc::path("item_id"));
    }

    #[test]
    fn path_params_get() {
        let params = PathParams::from_pairs(vec![("id".to_string(), "42".to_string())]);
        assert_eq!(params.get("id"), Some("42"));
        assert_eq!(params.get("unknown"), None);
    }

    #[test]
    fn path_params_len() {
        let params = PathParams::new();
        assert!(params.is_empty());
        assert_eq!(params.len(), 0);

        let params = PathParams::from_pairs(vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
        ]);
        assert!(!params.is_empty());
        assert_eq!(params.len(), 2);
    }

    #[test]
    fn path_extract_single_i64() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("id", "42")]);

        let result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        let Path(id) = result.unwrap();
        assert_eq!(id, 42);
    }

    #[test]
    fn path_extract_single_string() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("name", "alice")]);

        let result = futures_executor::block_on(Path::<String>::from_request(&ctx, &mut req));
        let Path(name) = result.unwrap();
        assert_eq!(name, "alice");
    }

    #[test]
    fn path_extract_single_u32() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("count", "100")]);

        let result = futures_executor::block_on(Path::<u32>::from_request(&ctx, &mut req));
        let Path(count) = result.unwrap();
        assert_eq!(count, 100);
    }

    #[test]
    fn path_extract_tuple() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("user_id", "42"), ("post_id", "99")]);

        let result = futures_executor::block_on(Path::<(i64, i64)>::from_request(&ctx, &mut req));
        let Path((user_id, post_id)) = result.unwrap();
        assert_eq!(user_id, 42);
        assert_eq!(post_id, 99);
    }

    #[test]
    fn path_extract_tuple_mixed_types() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("name", "alice"), ("id", "123")]);

        let result =
            futures_executor::block_on(Path::<(String, i64)>::from_request(&ctx, &mut req));
        let Path((name, id)) = result.unwrap();
        assert_eq!(name, "alice");
        assert_eq!(id, 123);
    }

    #[test]
    fn path_extract_struct() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct UserPath {
            user_id: i64,
            post_id: i64,
        }

        let ctx = test_context();
        let mut req = request_with_params(vec![("user_id", "42"), ("post_id", "99")]);

        let result = futures_executor::block_on(Path::<UserPath>::from_request(&ctx, &mut req));
        let Path(path) = result.unwrap();
        assert_eq!(path.user_id, 42);
        assert_eq!(path.post_id, 99);
    }

    #[test]
    fn path_extract_missing_params() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        // No PathParams extension set

        let result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        assert!(matches!(result, Err(PathExtractError::MissingPathParams)));
    }

    #[test]
    fn path_extract_invalid_type() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("id", "not_a_number")]);

        let result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(PathExtractError::InvalidValue { name, .. }) if name == "id"
        ));
    }

    #[test]
    fn path_extract_negative_for_unsigned() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("count", "-5")]);

        let result = futures_executor::block_on(Path::<u32>::from_request(&ctx, &mut req));
        assert!(matches!(result, Err(PathExtractError::InvalidValue { .. })));
    }

    #[test]
    fn path_extract_f64() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("price", "19.99")]);

        let result = futures_executor::block_on(Path::<f64>::from_request(&ctx, &mut req));
        let Path(price) = result.unwrap();
        assert!((price - 19.99).abs() < 0.001);
    }

    #[test]
    fn path_deref() {
        let path = Path(42i64);
        assert_eq!(*path, 42);
    }

    #[test]
    fn path_into_inner() {
        let path = Path("hello".to_string());
        assert_eq!(path.into_inner(), "hello");
    }

    #[test]
    fn path_error_display() {
        let err = PathExtractError::MissingPathParams;
        assert!(err.to_string().contains("not available"));

        let err = PathExtractError::MissingParam {
            name: "user_id".to_string(),
        };
        assert!(err.to_string().contains("user_id"));

        let err = PathExtractError::InvalidValue {
            name: "id".to_string(),
            value: "abc".to_string(),
            expected: "i64",
            message: "invalid digit".to_string(),
        };
        assert!(err.to_string().contains("id"));
        assert!(err.to_string().contains("abc"));
        assert!(err.to_string().contains("i64"));
    }

    #[test]
    fn path_extract_bool() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("active", "true")]);

        let result = futures_executor::block_on(Path::<bool>::from_request(&ctx, &mut req));
        let Path(active) = result.unwrap();
        assert!(active);
    }

    #[test]
    fn path_extract_char() {
        let ctx = test_context();
        let mut req = request_with_params(vec![("letter", "A")]);

        let result = futures_executor::block_on(Path::<char>::from_request(&ctx, &mut req));
        let Path(letter) = result.unwrap();
        assert_eq!(letter, 'A');
    }
}

#[cfg(test)]
mod query_tests {
    use super::*;
    use crate::request::Method;
    use serde::Deserialize;

    // Helper to create a test context
    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    // Helper to create a request with query string
    fn request_with_query(query: &str) -> Request {
        let mut req = Request::new(Method::Get, "/test");
        req.set_query(Some(query.to_string()));
        req
    }

    #[test]
    fn query_params_parse() {
        let params = QueryParams::parse("a=1&b=2&c=3");
        assert_eq!(params.get("a"), Some("1"));
        assert_eq!(params.get("b"), Some("2"));
        assert_eq!(params.get("c"), Some("3"));
        assert_eq!(params.get("d"), None);
    }

    #[test]
    fn query_params_multi_value() {
        let params = QueryParams::parse("tag=rust&tag=web&tag=api");
        assert_eq!(params.get("tag"), Some("rust")); // First value
        assert_eq!(params.get_all("tag"), vec!["rust", "web", "api"]);
    }

    #[test]
    fn query_params_percent_decode() {
        let params = QueryParams::parse("msg=hello%20world&name=caf%C3%A9");
        assert_eq!(params.get("msg"), Some("hello world"));
        assert_eq!(params.get("name"), Some("café"));
    }

    #[test]
    fn query_params_plus_as_space() {
        let params = QueryParams::parse("msg=hello+world");
        assert_eq!(params.get("msg"), Some("hello world"));
    }

    #[test]
    fn query_params_empty_value() {
        let params = QueryParams::parse("flag&name=alice");
        assert!(params.contains("flag"));
        assert_eq!(params.get("flag"), Some(""));
        assert_eq!(params.get("name"), Some("alice"));
    }

    #[test]
    fn query_extract_struct() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct SearchParams {
            q: String,
            page: i32,
        }

        let ctx = test_context();
        let mut req = request_with_query("q=rust&page=5");

        let result =
            futures_executor::block_on(Query::<SearchParams>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.q, "rust");
        assert_eq!(params.page, 5);
    }

    #[test]
    fn query_extract_optional_field() {
        #[derive(Deserialize, Debug)]
        struct Params {
            required: String,
            optional: Option<i32>,
        }

        let ctx = test_context();

        // With optional present
        let mut req = request_with_query("required=hello&optional=42");
        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.required, "hello");
        assert_eq!(params.optional, Some(42));

        // Without optional
        let mut req = request_with_query("required=hello");
        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.required, "hello");
        assert_eq!(params.optional, None);
    }

    #[test]
    fn query_extract_multi_value() {
        #[derive(Deserialize, Debug)]
        struct Params {
            tags: Vec<String>,
        }

        let ctx = test_context();
        let mut req = request_with_query("tags=rust&tags=web&tags=api");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.tags, vec!["rust", "web", "api"]);
    }

    #[test]
    fn fixed_form_fields_and_root_query_tuples_reject_extra_values() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Pair(u8, u8);
        #[derive(Debug, Deserialize)]
        struct Model {
            coordinates: Pair,
        }

        let good = deserialize_form::<Model>("coordinates=4&coordinates=9").unwrap();
        assert_eq!(good.coordinates, Pair(4, 9));
        for field in ["coordinates=4", "coordinates=4&coordinates=9&coordinates=2"] {
            assert!(deserialize_form::<Model>(field).is_err());
        }
        let params = QueryParams::parse("a=4&b=9&c=2");
        assert!(Pair::deserialize(QueryDeserializer::new(&params)).is_err());
        assert!(<[u8; 2]>::deserialize(QueryDeserializer::new(&params)).is_err());
        assert_eq!(
            Vec::<u8>::deserialize(QueryDeserializer::new(&params)).unwrap(),
            [4, 9, 2]
        );
    }

    #[test]
    fn query_and_form_extract_full_width_integer_models() {
        #[derive(Deserialize)]
        struct Model {
            id: u128,
            delta: Option<i128>,
            history: Vec<u128>,
        }

        let ctx = test_context();
        let fields = format!(
            "history=7&id={}&delta={}&history={}&id=4",
            u128::MAX,
            i128::MIN,
            u128::MAX
        );
        let mut query = request_with_query(&fields);
        let model = futures_executor::block_on(Query::<Model>::from_request(&ctx, &mut query))
            .unwrap()
            .0;
        assert_eq!(model.id, u128::MAX);
        assert_eq!(model.delta, Some(i128::MIN));
        assert_eq!(model.history, [7, u128::MAX]);

        let mut form = Request::new(Method::Post, "/test");
        form.headers_mut().insert(
            "content-type",
            b"application/x-www-form-urlencoded".to_vec(),
        );
        form.set_body(Body::Bytes(fields.into_bytes()));
        let model = futures_executor::block_on(Form::<Model>::from_request(&ctx, &mut form))
            .unwrap()
            .0;
        assert_eq!(model.id, 4);
        assert_eq!(model.delta, Some(i128::MIN));
        assert_eq!(model.history, [7, u128::MAX]);
    }

    #[test]
    fn query_wide_scalars_and_sequences_keep_precision_and_typed_errors() {
        let ctx = test_context();
        let mut query = request_with_query(&format!("id={}", u128::MAX));
        let id = futures_executor::block_on(Query::<u128>::from_request(&ctx, &mut query)).unwrap();
        assert_eq!(id.0, u128::MAX);

        query.insert_extension(QueryParams::parse(&format!(
            "a={}&b={}",
            i128::MIN,
            i128::MAX
        )));
        let delta =
            futures_executor::block_on(Query::<i128>::from_request(&ctx, &mut query)).unwrap();
        assert_eq!(delta.0, i128::MIN);
        let list =
            futures_executor::block_on(Query::<Vec<i128>>::from_request(&ctx, &mut query)).unwrap();
        assert_eq!(list.0, [i128::MIN, i128::MAX]);

        #[derive(Debug, Deserialize)]
        struct Batch {
            #[serde(rename = "id")]
            _ids: Vec<u128>,
        }
        let overflow = format!("{}0", u128::MAX);
        let mut query = request_with_query(&format!("id=0&id={overflow}"));
        let err =
            futures_executor::block_on(Query::<Batch>::from_request_optional(&ctx, &mut query))
                .unwrap_err();
        assert!(
            matches!(err, QueryExtractError::InvalidValue { name, value, expected: "u128", .. }
            if name == "id" && value == overflow)
        );
    }

    #[test]
    fn query_extract_default_value() {
        #[derive(Deserialize, Debug)]
        struct Params {
            name: String,
            #[serde(default)]
            limit: i32,
        }

        let ctx = test_context();
        let mut req = request_with_query("name=test");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.name, "test");
        assert_eq!(params.limit, 0); // Default for i32
    }

    #[test]
    fn query_extract_bool() {
        #[derive(Deserialize, Debug)]
        struct Params {
            active: bool,
            archived: bool,
        }

        let ctx = test_context();
        let mut req = request_with_query("active=true&archived=false");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert!(params.active);
        assert!(!params.archived);
    }

    #[test]
    fn query_extract_bool_variants() {
        #[derive(Deserialize, Debug)]
        struct Params {
            a: bool,
            b: bool,
            c: bool,
        }

        let ctx = test_context();
        let mut req = request_with_query("a=1&b=yes&c=on");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert!(params.a);
        assert!(params.b);
        assert!(params.c);
    }

    #[test]
    fn query_extract_missing_required_fails() {
        #[derive(Deserialize, Debug)]
        #[allow(dead_code)]
        struct Params {
            required: String,
        }

        let ctx = test_context();
        let mut req = request_with_query("other=value");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        assert!(result.is_err());
    }

    #[test]
    fn query_extract_invalid_type_fails() {
        #[derive(Deserialize, Debug)]
        #[allow(dead_code)]
        struct Params {
            count: i32,
        }

        let ctx = test_context();
        let mut req = request_with_query("count=not_a_number");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        assert!(result.is_err());
    }

    #[test]
    fn query_extract_empty_query() {
        #[derive(Deserialize, Debug, Default)]
        struct Params {
            #[serde(default)]
            name: String,
        }

        let ctx = test_context();
        let mut req = request_with_query("");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.name, "");
    }

    #[test]
    fn query_extract_float() {
        #[derive(Deserialize, Debug)]
        struct Params {
            price: f64,
        }

        let ctx = test_context();
        let mut req = request_with_query("price=29.99");

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert!((params.price - 29.99).abs() < 0.001);
    }

    #[test]
    fn query_deref() {
        #[derive(Deserialize, Debug)]
        struct Params {
            name: String,
        }

        let query = Query(Params {
            name: "test".to_string(),
        });
        assert_eq!(query.name, "test");
    }

    #[test]
    fn query_into_inner() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct Params {
            value: i32,
        }

        let query = Query(Params { value: 42 });
        assert_eq!(query.into_inner(), Params { value: 42 });
    }

    #[test]
    fn query_error_display() {
        let err = QueryExtractError::MissingParam {
            name: "user_id".to_string(),
        };
        assert!(err.to_string().contains("user_id"));

        let err = QueryExtractError::InvalidValue {
            name: "count".to_string(),
            value: "abc".to_string(),
            expected: "i32",
            message: "invalid digit".to_string(),
        };
        assert!(err.to_string().contains("count"));
        assert!(err.to_string().contains("abc"));
        assert!(err.to_string().contains("i32"));
    }

    #[test]
    fn query_params_keys() {
        let params = QueryParams::parse("a=1&b=2&a=3&c=4");
        let keys: Vec<&str> = params.keys().collect();
        assert_eq!(keys, vec!["a", "b", "c"]); // Unique keys in order
    }

    #[test]
    fn query_params_len() {
        let params = QueryParams::parse("a=1&b=2&c=3");
        assert_eq!(params.len(), 3);
        assert!(!params.is_empty());

        let empty = QueryParams::new();
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());
    }
}

// ============================================================================
// Optional Extraction Tests
// ============================================================================

#[cfg(test)]
mod optional_tests {
    use super::*;
    use crate::request::Method;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 99999)
    }

    // --- Option<Json<T>> Tests ---

    #[test]
    fn optional_rejects_present_malformed_json() {
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{ malformed".to_vec()));

        // Optional input may be absent. It must not turn present invalid input
        // into absence and allow the handler to continue with a default value.
        assert!(
            futures_executor::block_on(Option::<Json<serde_json::Value>>::from_request(
                &ctx, &mut req,
            ))
            .is_err()
        );
    }

    #[test]
    fn optional_rejects_present_invalid_query() {
        #[derive(serde::Deserialize)]
        struct Input {
            #[serde(rename = "page")]
            _page: u32,
        }
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.set_query(Some("page=invalid".to_owned()));
        assert!(
            futures_executor::block_on(Option::<Query<Input>>::from_request(&ctx, &mut req))
                .is_err()
        );
    }

    #[test]
    fn optional_json_present_valid() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            value: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{\"value\": 42}".to_vec()));

        let result = futures_executor::block_on(Option::<Json<Data>>::from_request(&ctx, &mut req));
        let Some(Json(data)) = result.unwrap() else {
            panic!("Expected Some");
        };
        assert_eq!(data.value, 42);
    }

    #[test]
    fn optional_json_invalid_content_type_preserves_rejection() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Data {
            value: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"text/plain".to_vec());
        req.set_body(Body::Bytes(b"{\"value\": 42}".to_vec()));

        let result = futures_executor::block_on(Option::<Json<Data>>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(JsonExtractError::UnsupportedMediaType { .. })
        ));
    }

    #[test]
    fn optional_json_missing_body_returns_none() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Data {
            value: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        // The source is absent even when a content type was supplied.

        let result = futures_executor::block_on(Option::<Json<Data>>::from_request(&ctx, &mut req));
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn optional_json_malformed_preserves_rejection() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Data {
            value: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{ not valid json }".to_vec()));

        let result = futures_executor::block_on(Option::<Json<Data>>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(JsonExtractError::DeserializeError { .. })
        ));
    }

    // --- Option<Path<T>> Tests ---

    #[test]
    fn optional_path_present_valid() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/users/42");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            "42".to_string(),
        )]));

        let result = futures_executor::block_on(Option::<Path<i64>>::from_request(&ctx, &mut req));
        let Some(Path(id)) = result.unwrap() else {
            panic!("Expected Some");
        };
        assert_eq!(id, 42);
    }

    #[test]
    fn optional_path_missing_routing_metadata_preserves_server_error() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/users/42");
        // No PathParams set

        let result = futures_executor::block_on(Option::<Path<i64>>::from_request(&ctx, &mut req));
        assert!(matches!(result, Err(PathExtractError::MissingPathParams)));
    }

    #[test]
    fn optional_path_invalid_type_preserves_rejection() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/users/abc");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            "abc".to_string(),
        )]));

        let result = futures_executor::block_on(Option::<Path<i64>>::from_request(&ctx, &mut req));
        assert!(matches!(result, Err(PathExtractError::InvalidValue { .. })));
    }

    // --- Option<Query<T>> Tests ---

    #[test]
    fn optional_query_present_valid() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            page: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/items");
        req.set_query(Some("page=5".to_string()));

        let result =
            futures_executor::block_on(Option::<Query<Params>>::from_request(&ctx, &mut req));
        let Some(Query(params)) = result.unwrap() else {
            panic!("Expected Some");
        };
        assert_eq!(params.page, 5);
    }

    #[test]
    fn optional_query_missing_returns_none() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Params {
            required: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/items");
        // No query set

        let result =
            futures_executor::block_on(Option::<Query<Params>>::from_request(&ctx, &mut req));
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn optional_query_invalid_type_preserves_rejection() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Params {
            page: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/items");
        req.set_query(Some("page=abc".to_string()));

        let result =
            futures_executor::block_on(Option::<Query<Params>>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(QueryExtractError::InvalidValue { .. })
        ));
    }

    #[test]
    fn optional_json_accepts_absence_and_null_but_preserves_transport_errors() {
        let ctx = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 1, 8);
        for body in [
            Body::Empty,
            Body::Bytes(Vec::new()),
            Body::Bytes(b"null".to_vec()),
            Body::streaming(asupersync::stream::iter([Ok(Vec::new())])),
        ] {
            let mut req = Request::new(Method::Post, "/test");
            req.headers_mut()
                .insert("content-type", b"application/json".to_vec());
            req.set_body(body);
            assert!(
                futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut req))
                    .unwrap()
                    .is_none()
            );
        }
        let mut absent = Request::new(Method::Post, "/test");
        assert!(
            futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut absent))
                .unwrap()
                .is_none()
        );

        let mut oversized = Request::new(Method::Post, "/test");
        oversized
            .headers_mut()
            .insert("content-type", b"application/json".to_vec());
        oversized.set_body(Body::Bytes(b"123456789".to_vec()));
        assert!(matches!(
            futures_executor::block_on(Option::<Json<u64>>::from_request(&ctx, &mut oversized)),
            Err(JsonExtractError::PayloadTooLarge { limit: 8, .. })
        ));

        let mut failed = Request::new(Method::Post, "/test");
        failed
            .headers_mut()
            .insert("content-type", b"application/json".to_vec());
        failed.set_body(Body::streaming(asupersync::stream::iter([
            Ok(Vec::new()),
            Err(RequestBodyStreamError::Io("read failed".into())),
        ])));
        assert!(matches!(
            futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut failed)),
            Err(JsonExtractError::ReadError { message }) if message.contains("read failed")
        ));
        let mut truncated = Request::new(Method::Post, "/test");
        truncated.set_body(Body::streaming_with_size(
            asupersync::stream::iter([Ok(Vec::new())]),
            1,
        ));
        assert!(matches!(
            futures_executor::block_on(Option::<Json<u32>>::from_request(&ctx, &mut truncated)),
            Err(JsonExtractError::ReadError { .. })
        ));
        let mut truncated_named = Request::new(Method::Post, "/test");
        truncated_named.set_body(Body::streaming_with_size(
            asupersync::stream::iter([Ok(Vec::new())]),
            1,
        ));
        assert!(matches!(
            futures_executor::block_on(JsonBodyFields::from_request(
                &ctx,
                &mut truncated_named,
                false
            )),
            Err(JsonExtractError::ReadError { .. })
        ));
    }

    #[test]
    fn optional_bodies_reject_malformed_framing_after_empty_or_valid_prefixes() {
        #[derive(serde::Deserialize)]
        struct Input {
            #[serde(rename = "value")]
            _value: u32,
        }

        fn malformed_body(prefix: &[u8]) -> Body {
            Body::streaming(asupersync::stream::iter([
                Ok(prefix.to_vec()),
                Err(RequestBodyStreamError::InvalidFraming(
                    "invalid chunk trailer".into(),
                )),
            ]))
        }

        let ctx = test_context();
        for prefix in [b"".as_slice(), br#"{"value":1}"#.as_slice()] {
            let mut req = json_request("");
            req.set_body(malformed_body(prefix));
            let Err(error) =
                futures_executor::block_on(Option::<Json<Input>>::from_request(&ctx, &mut req))
            else {
                panic!("malformed framing must not become an absent or successful JSON body");
            };
            assert!(matches!(
                &error,
                JsonExtractError::ReadError { message } if message.contains("invalid chunk trailer")
            ));
            assert_eq!(
                error.into_response().status(),
                crate::response::StatusCode::BAD_REQUEST
            );
        }

        for prefix in [b"".as_slice(), b"value=1".as_slice()] {
            let mut req = Request::new(Method::Post, "/test");
            req.headers_mut().insert(
                "content-type",
                b"application/x-www-form-urlencoded".to_vec(),
            );
            req.set_body(malformed_body(prefix));
            let Err(error) =
                futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut req))
            else {
                panic!("malformed framing must not become an absent or successful form body");
            };
            assert!(matches!(
                &error.kind,
                FormExtractErrorKind::ReadError(message) if message.contains("invalid chunk trailer")
            ));
            assert_eq!(
                error.into_response().status(),
                crate::response::StatusCode::BAD_REQUEST
            );
        }

        let multipart =
            b"--upload\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\n1\r\n--upload--\r\n";
        for prefix in [b"".as_slice(), multipart.as_slice()] {
            let mut req = Request::new(Method::Post, "/test");
            req.headers_mut().insert(
                "content-type",
                b"multipart/form-data; boundary=upload".to_vec(),
            );
            req.set_body(malformed_body(prefix));
            let Err(error) = futures_executor::block_on(
                Option::<multipart::MultipartForm>::from_request(&ctx, &mut req),
            ) else {
                panic!("malformed framing must not become an absent or successful multipart body");
            };
            assert!(matches!(
                &error,
                MultipartExtractError::BadRequest { message }
                    if message.contains("invalid chunk trailer")
            ));
            assert_eq!(
                error.into_response().status(),
                crate::response::StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn optional_models_reject_missing_fields_in_supplied_input() {
        #[derive(serde::Deserialize)]
        struct Input {
            #[serde(rename = "first")]
            _first: u32,
            #[serde(rename = "second")]
            _second: u32,
        }
        let ctx = test_context();
        let mut query = Request::new(Method::Get, "/test");
        query.set_query(Some("first=1".into()));
        assert!(matches!(
            futures_executor::block_on(Option::<Query<Input>>::from_request(&ctx, &mut query)),
            Err(QueryExtractError::MissingParam { name }) if name == "second"
        ));
        let mut json = Request::new(Method::Post, "/test");
        json.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        json.set_body(Body::Bytes(br#"{"first":1}"#.to_vec()));
        assert!(matches!(
            futures_executor::block_on(Option::<Json<Input>>::from_request(&ctx, &mut json)),
            Err(JsonExtractError::Validation(_))
        ));
        let mut form = Request::new(Method::Post, "/test");
        form.headers_mut().insert(
            "content-type",
            b"application/x-www-form-urlencoded".to_vec(),
        );
        form.set_body(Body::Bytes(b"first=1".to_vec()));
        assert!(matches!(
            futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut form)),
            Err(FormExtractError {
                kind: FormExtractErrorKind::Validation(_)
            })
        ));
    }

    #[test]
    fn optional_forms_preserve_streamed_input_limits_and_read_failures() {
        #[derive(serde::Deserialize)]
        struct Input {
            value: u32,
        }
        let ctx = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 1, 16);
        for body in [
            Body::Empty,
            Body::streaming(asupersync::stream::iter([Ok(Vec::new())])),
        ] {
            let mut req = Request::new(Method::Post, "/test");
            req.set_body(body);
            assert!(
                futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut req))
                    .unwrap()
                    .is_none()
            );
        }
        let mut present = Request::new(Method::Post, "/test");
        present.headers_mut().insert(
            "content-type",
            b"application/x-www-form-urlencoded".to_vec(),
        );
        // Even a zero length hint must not hide a supplied streamed value.
        present.set_body(Body::streaming_with_size(
            asupersync::stream::iter([Ok(Vec::new()), Ok(b"val".to_vec()), Ok(b"ue=42".to_vec())]),
            0,
        ));
        let input =
            futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut present))
                .unwrap()
                .unwrap();
        assert_eq!(input.value, 42);
        let replay =
            futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut present))
                .unwrap()
                .unwrap();
        assert_eq!(replay.value, 42);

        for (body, too_large) in [
            (
                Body::streaming(asupersync::stream::iter([Ok(vec![b'x'; 17])])),
                true,
            ),
            (
                Body::streaming(asupersync::stream::iter([
                    Ok(b"value=".to_vec()),
                    Err(RequestBodyStreamError::Io("late read failure".into())),
                ])),
                false,
            ),
            (
                Body::streaming_with_size(asupersync::stream::iter([Ok(Vec::new())]), 4),
                false,
            ),
        ] {
            let mut req = Request::new(Method::Post, "/test");
            req.headers_mut().insert(
                "content-type",
                b"application/x-www-form-urlencoded".to_vec(),
            );
            req.set_body(body);
            let result =
                futures_executor::block_on(Option::<Form<Input>>::from_request(&ctx, &mut req));
            if too_large {
                assert!(matches!(
                    result,
                    Err(FormExtractError {
                        kind: FormExtractErrorKind::PayloadTooLarge { limit: 16, .. }
                    })
                ));
            } else {
                assert!(matches!(
                    result,
                    Err(FormExtractError {
                        kind: FormExtractErrorKind::ReadError(_)
                    })
                ));
            }
        }
    }

    #[test]
    fn optional_forms_yield_while_probing_ready_empty_chunks() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Wake, Waker};

        #[derive(serde::Deserialize)]
        struct Input {
            value: u32,
        }

        struct WakeCount(AtomicUsize);

        impl Wake for WakeCount {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        const EMPTY_CHUNKS: usize = 1024;
        let consumed = Arc::new(AtomicUsize::new(0));
        let empty_counter = Arc::clone(&consumed);
        let chunks = (0..EMPTY_CHUNKS)
            .map(move |_| {
                empty_counter.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            })
            .chain([Ok(b"value=".to_vec()), Ok(b"42".to_vec())]);
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut().insert(
            "content-type",
            b"application/x-www-form-urlencoded".to_vec(),
        );
        req.set_body(Body::streaming(asupersync::stream::iter(chunks)));
        let mut extraction = Box::pin(Option::<Form<Input>>::from_request(&ctx, &mut req));
        let wakes = Arc::new(WakeCount(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&wakes));
        let mut task_cx = Context::from_waker(&waker);

        // The first poll must yield before draining a finite, always-ready
        // prefix, and arrange another poll without depending on body I/O.
        assert!(extraction.as_mut().poll(&mut task_cx).is_pending());
        assert!((1..EMPTY_CHUNKS).contains(&consumed.load(Ordering::SeqCst)));
        assert!(wakes.0.load(Ordering::SeqCst) > 0);

        let input = futures_executor::block_on(extraction).unwrap().unwrap();
        assert_eq!(input.value, 42);
        assert_eq!(consumed.load(Ordering::SeqCst), EMPTY_CHUNKS);
    }

    #[test]
    fn optional_multipart_preserves_incremental_input_and_rejections() {
        let ctx = test_context();
        let body =
            b"--b\r\nContent-Disposition: form-data; name=\"value\"\r\n\r\nhello\r\n--b--\r\n";
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"multipart/form-data; boundary=b".to_vec());
        let chunks = std::iter::once(Ok(Vec::new()))
            .chain(body.chunks(3).map(|chunk| Ok(chunk.to_vec())))
            .collect::<Vec<_>>();
        req.set_body(Body::streaming(asupersync::stream::iter(chunks)));
        let form = futures_executor::block_on(Option::<multipart::MultipartForm>::from_request(
            &ctx, &mut req,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(form.get_field("value"), Some("hello"));

        let mut absent = Request::new(Method::Post, "/test");
        absent.set_body(Body::streaming(asupersync::stream::iter([Ok(Vec::new())])));
        assert!(
            futures_executor::block_on(Option::<multipart::MultipartForm>::from_request(
                &ctx,
                &mut absent
            ))
            .unwrap()
            .is_none()
        );
        let mut malformed = Request::new(Method::Post, "/test");
        malformed
            .headers_mut()
            .insert("content-type", b"multipart/form-data".to_vec());
        malformed.set_body(Body::Bytes(body.to_vec()));
        assert!(matches!(
            futures_executor::block_on(Option::<multipart::MultipartForm>::from_request(
                &ctx,
                &mut malformed
            )),
            Err(MultipartExtractError::BadRequest { .. })
        ));
    }

    #[test]
    fn optional_headers_and_cookies_reject_malformed_supplied_values() {
        struct Count;
        impl HeaderName for Count {
            const NAME: &'static str = "x-count";
        }
        impl CookieName for Count {
            const NAME: &'static str = "count";
        }
        let ctx = test_context();
        let mut absent = Request::new(Method::Get, "/test");
        assert!(
            futures_executor::block_on(Option::<NamedHeader<u32, Count>>::from_request(
                &ctx,
                &mut absent
            ))
            .unwrap()
            .is_none()
        );
        assert!(
            futures_executor::block_on(Option::<Cookie<u32, Count>>::from_request(
                &ctx,
                &mut absent
            ))
            .unwrap()
            .is_none()
        );
        for value in [b"invalid".as_slice(), &[0xff]] {
            let mut req = Request::new(Method::Get, "/test");
            req.headers_mut().insert("x-count", value.to_vec());
            assert!(
                futures_executor::block_on(Option::<NamedHeader<u32, Count>>::from_request(
                    &ctx, &mut req
                ))
                .is_err()
            );
        }
        for value in [b"count=invalid".as_slice(), b"count=".as_slice(), &[0xff]] {
            let mut req = Request::new(Method::Get, "/test");
            req.headers_mut().insert("cookie", value.to_vec());
            assert!(
                futures_executor::block_on(Option::<Cookie<u32, Count>>::from_request(
                    &ctx, &mut req
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn optional_api_keys_reject_invalid_encoding_and_empty_values() {
        let ctx = test_context();
        for config in [ApiKeyConfig::header("x-key"), ApiKeyConfig::cookie("key")] {
            let header = if config.location == ApiKeyLocation::Header {
                "x-key"
            } else {
                "cookie"
            };
            let mut req = Request::new(Method::Get, "/test");
            req.insert_extension(config);
            assert!(
                futures_executor::block_on(Option::<ApiKey>::from_request(&ctx, &mut req))
                    .unwrap()
                    .is_none()
            );
            req.headers_mut().insert(header, vec![0xff]);
            assert!(matches!(
                futures_executor::block_on(Option::<ApiKey>::from_request(&ctx, &mut req)),
                Err(ApiKeyError {
                    kind: ApiKeyErrorKind::InvalidUtf8,
                    ..
                })
            ));
            req.headers_mut().insert(
                header,
                if header == "cookie" {
                    b"key=".to_vec()
                } else {
                    Vec::new()
                },
            );
            assert!(matches!(
                futures_executor::block_on(Option::<ApiKey>::from_request(&ctx, &mut req)),
                Err(ApiKeyError {
                    kind: ApiKeyErrorKind::Empty,
                    ..
                })
            ));
        }
    }

    #[test]
    fn optional_auth_preserves_alternatives_but_rejects_selected_malformed_credentials() {
        fn check<T: FromRequest>(malformed: &[u8], other_scheme: &[u8]) {
            let ctx = test_context();
            for header in [None, Some(other_scheme)] {
                let mut req = Request::new(Method::Get, "/test");
                if let Some(header) = header {
                    req.headers_mut().insert("authorization", header.to_vec());
                }
                assert!(matches!(
                    futures_executor::block_on(Option::<T>::from_request(&ctx, &mut req)),
                    Ok(None)
                ));
            }
            for header in [malformed, b"".as_slice(), &[0xff]] {
                let mut req = Request::new(Method::Get, "/test");
                req.headers_mut().insert("authorization", header.to_vec());
                let result = futures_executor::block_on(Option::<T>::from_request(&ctx, &mut req));
                let Err(error) = result else {
                    panic!("malformed selected credentials must reject");
                };
                assert_eq!(
                    error.into_response().status(),
                    crate::response::StatusCode::UNAUTHORIZED
                );
            }
        }
        check::<BearerToken>(b"Bearer", b"Basic dXNlcjpwYXNz");
        check::<OAuth2PasswordBearer>(b"Bearer", b"Basic dXNlcjpwYXNz");
        check::<BasicAuth>(b"Basic !!!!", b"Bearer token");
        check::<crate::digest::DigestAuth>(b"Digest missing-fields", b"Bearer token");
    }

    #[test]
    fn optional_custom_extractors_do_not_guess_absence_from_status_codes() {
        struct Rejected;
        impl FromRequest for Rejected {
            type Error = HttpError;
            async fn from_request(
                _ctx: &RequestContext,
                _req: &mut Request,
            ) -> Result<Self, Self::Error> {
                Err(HttpError::not_found().with_detail("custom rejection"))
            }
        }
        let mut req = Request::new(Method::Get, "/test");
        let result =
            futures_executor::block_on(Option::<Rejected>::from_request(&test_context(), &mut req));
        let Err(error) = result else {
            panic!("custom errors must propagate by default");
        };
        assert_eq!(error.status, crate::response::StatusCode::NOT_FOUND);
    }

    // --- Option<State<T>> Tests ---

    #[test]
    fn optional_state_present() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/");
        let app_state = AppState::new().with(42i32);
        req.insert_extension(app_state);

        let result = futures_executor::block_on(Option::<State<i32>>::from_request(&ctx, &mut req));
        let Some(State(val)) = result.unwrap() else {
            panic!("Expected Some");
        };
        assert_eq!(val, 42);
    }

    #[test]
    fn optional_state_missing_returns_none() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/");
        // No AppState set

        let result = futures_executor::block_on(Option::<State<i32>>::from_request(&ctx, &mut req));
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn optional_state_wrong_type_returns_none() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/");
        let app_state = AppState::new().with("string".to_string()); // String, not i32
        req.insert_extension(app_state);

        let result = futures_executor::block_on(Option::<State<i32>>::from_request(&ctx, &mut req));
        assert!(result.unwrap().is_none());
    }
}

// ============================================================================
// Multiple Extractors Combination Tests
// ============================================================================

#[cfg(test)]
mod combination_tests {
    use super::*;
    use crate::request::Method;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 88888)
    }

    #[test]
    fn path_and_query_together() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct QueryParams {
            limit: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/users/42");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            "42".to_string(),
        )]));
        req.set_query(Some("limit=10".to_string()));

        // Extract path
        let path_result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        let Path(user_id) = path_result.unwrap();
        assert_eq!(user_id, 42);

        // Extract query
        let query_result =
            futures_executor::block_on(Query::<QueryParams>::from_request(&ctx, &mut req));
        let Query(params) = query_result.unwrap();
        assert_eq!(params.limit, 10);
    }

    #[test]
    fn json_body_and_path() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct CreateItem {
            name: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/categories/5/items");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{\"name\": \"Widget\"}".to_vec()));
        req.insert_extension(PathParams::from_pairs(vec![(
            "cat_id".to_string(),
            "5".to_string(),
        )]));

        // Extract path first (doesn't consume body)
        let path_result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        let Path(cat_id) = path_result.unwrap();
        assert_eq!(cat_id, 5);

        // Extract JSON body
        let json_result =
            futures_executor::block_on(Json::<CreateItem>::from_request(&ctx, &mut req));
        let Json(item) = json_result.unwrap();
        assert_eq!(item.name, "Widget");
    }

    #[test]
    fn state_and_query() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct SearchParams {
            q: String,
        }

        #[derive(Clone, PartialEq, Debug)]
        struct Config {
            max_results: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/search");
        req.set_query(Some("q=hello".to_string()));
        let app_state = AppState::new().with(Config { max_results: 100 });
        req.insert_extension(app_state);

        // Extract state
        let state_result =
            futures_executor::block_on(State::<Config>::from_request(&ctx, &mut req));
        let State(config) = state_result.unwrap();
        assert_eq!(config.max_results, 100);

        // Extract query
        let query_result =
            futures_executor::block_on(Query::<SearchParams>::from_request(&ctx, &mut req));
        let Query(params) = query_result.unwrap();
        assert_eq!(params.q, "hello");
    }

    #[test]
    fn multiple_path_params_with_struct() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct CommentPath {
            post_id: i64,
            comment_id: i64,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/posts/123/comments/456");
        req.insert_extension(PathParams::from_pairs(vec![
            ("post_id".to_string(), "123".to_string()),
            ("comment_id".to_string(), "456".to_string()),
        ]));

        let result = futures_executor::block_on(Path::<CommentPath>::from_request(&ctx, &mut req));
        let Path(path) = result.unwrap();
        assert_eq!(path.post_id, 123);
        assert_eq!(path.comment_id, 456);
    }

    #[test]
    fn optional_mixed_with_required() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct OptionalParams {
            page: Option<i32>,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/users/42");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            "42".to_string(),
        )]));

        // Required path - should succeed
        let path_result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        let Path(id) = path_result.unwrap();
        assert_eq!(id, 42);

        // Optional query - should return default None
        let query_result =
            futures_executor::block_on(Query::<OptionalParams>::from_request(&ctx, &mut req));
        let Query(params) = query_result.unwrap();
        assert_eq!(params.page, None);
    }

    #[test]
    fn request_context_extraction() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/");

        let result = futures_executor::block_on(RequestContext::from_request(&ctx, &mut req));
        let extracted_ctx = result.unwrap();
        assert_eq!(extracted_ctx.request_id(), ctx.request_id());
    }

    #[test]
    fn triple_extraction_path_query_state() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct QueryFilter {
            status: String,
        }

        #[derive(Clone)]
        struct DbPool {
            connection_count: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/projects/99/tasks");
        req.insert_extension(PathParams::from_pairs(vec![(
            "project_id".to_string(),
            "99".to_string(),
        )]));
        req.set_query(Some("status=active".to_string()));
        let app_state = AppState::new().with(DbPool {
            connection_count: 10,
        });
        req.insert_extension(app_state);

        // Path
        let Path(project_id): Path<i32> =
            futures_executor::block_on(Path::<i32>::from_request(&ctx, &mut req)).unwrap();
        assert_eq!(project_id, 99);

        // Query
        let Query(filter): Query<QueryFilter> =
            futures_executor::block_on(Query::<QueryFilter>::from_request(&ctx, &mut req)).unwrap();
        assert_eq!(filter.status, "active");

        // State
        let State(pool): State<DbPool> =
            futures_executor::block_on(State::<DbPool>::from_request(&ctx, &mut req)).unwrap();
        assert_eq!(pool.connection_count, 10);
    }
}

// ============================================================================
// Edge Case Tests
// ============================================================================

#[cfg(test)]
mod edge_case_tests {
    use super::*;
    use crate::request::Method;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 77777)
    }

    // --- Unicode and Special Characters ---

    #[test]
    fn json_with_unicode() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            name: String,
            emoji: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(
            r#"{"name": "日本語", "emoji": "🎉🚀"}"#.as_bytes().to_vec(),
        ));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        let Json(data) = result.unwrap();
        assert_eq!(data.name, "日本語");
        assert_eq!(data.emoji, "🎉🚀");
    }

    #[test]
    fn query_with_unicode_percent_encoded() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Search {
            q: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/search");
        // "こんにちは" (hello in Japanese), percent-encoded
        req.set_query(Some(
            "q=%E3%81%93%E3%82%93%E3%81%AB%E3%81%A1%E3%81%AF".to_string(),
        ));

        let result = futures_executor::block_on(Query::<Search>::from_request(&ctx, &mut req));
        let Query(search) = result.unwrap();
        assert_eq!(search.q, "こんにちは");
    }

    #[test]
    fn path_with_unicode() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/users/用户123");
        req.insert_extension(PathParams::from_pairs(vec![(
            "name".to_string(),
            "用户123".to_string(),
        )]));

        let result = futures_executor::block_on(Path::<String>::from_request(&ctx, &mut req));
        let Path(name) = result.unwrap();
        assert_eq!(name, "用户123");
    }

    // --- Boundary Values ---

    #[test]
    fn path_max_i64() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/items/9223372036854775807");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            "9223372036854775807".to_string(),
        )]));

        let result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        let Path(id) = result.unwrap();
        assert_eq!(id, i64::MAX);
    }

    #[test]
    fn path_min_i64() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/items/-9223372036854775808");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            "-9223372036854775808".to_string(),
        )]));

        let result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        let Path(id) = result.unwrap();
        assert_eq!(id, i64::MIN);
    }

    #[test]
    fn path_overflow_i64_fails() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/items/9223372036854775808");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            "9223372036854775808".to_string(), // i64::MAX + 1
        )]));

        let result = futures_executor::block_on(Path::<i64>::from_request(&ctx, &mut req));
        assert!(result.is_err());
    }

    #[test]
    fn query_with_empty_value() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            key: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.set_query(Some("key=".to_string()));

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.key, "");
    }

    #[test]
    fn query_with_only_key_no_equals() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            flag: Option<String>,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.set_query(Some("flag".to_string()));

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        // Key without = should have empty string value
        assert_eq!(params.flag, Some(String::new()));
    }

    #[test]
    fn json_empty_object() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Empty {}

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{}".to_vec()));

        let result = futures_executor::block_on(Json::<Empty>::from_request(&ctx, &mut req));
        assert!(result.is_ok());
    }

    #[test]
    fn json_with_null_field() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            value: Option<i32>,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{\"value\": null}".to_vec()));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        let Json(data) = result.unwrap();
        assert_eq!(data.value, None);
    }

    #[test]
    fn json_with_nested_objects() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Address {
            city: String,
            zip: String,
        }

        #[derive(Deserialize, PartialEq, Debug)]
        struct User {
            name: String,
            address: Address,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(
            b"{\"name\": \"Alice\", \"address\": {\"city\": \"NYC\", \"zip\": \"10001\"}}".to_vec(),
        ));

        let result = futures_executor::block_on(Json::<User>::from_request(&ctx, &mut req));
        let Json(user) = result.unwrap();
        assert_eq!(user.name, "Alice");
        assert_eq!(user.address.city, "NYC");
        assert_eq!(user.address.zip, "10001");
    }

    #[test]
    fn json_with_array() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            items: Vec<i32>,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(b"{\"items\": [1, 2, 3, 4, 5]}".to_vec()));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        let Json(data) = result.unwrap();
        assert_eq!(data.items, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn path_with_special_chars() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/files/my-file_v2.txt");
        req.insert_extension(PathParams::from_pairs(vec![(
            "filename".to_string(),
            "my-file_v2.txt".to_string(),
        )]));

        let result = futures_executor::block_on(Path::<String>::from_request(&ctx, &mut req));
        let Path(filename) = result.unwrap();
        assert_eq!(filename, "my-file_v2.txt");
    }

    #[test]
    fn query_with_special_chars_encoded() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            value: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        // Encoded: "hello world & more"
        req.set_query(Some("value=hello%20world%20%26%20more".to_string()));

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.value, "hello world & more");
    }

    #[test]
    fn query_multiple_values_same_key() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            tags: Vec<String>,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        req.set_query(Some("tags=a&tags=b&tags=c".to_string()));

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.tags, vec!["a", "b", "c"]);
    }

    #[test]
    fn path_empty_string() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/items//details");
        req.insert_extension(PathParams::from_pairs(vec![(
            "id".to_string(),
            String::new(),
        )]));

        let result = futures_executor::block_on(Path::<String>::from_request(&ctx, &mut req));
        let Path(id) = result.unwrap();
        assert_eq!(id, "");
    }

    #[test]
    fn json_with_escaped_quotes() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            message: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(
            b"{\"message\": \"He said \\\"hello\\\"\"}".to_vec(),
        ));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        let Json(data) = result.unwrap();
        assert_eq!(data.message, "He said \"hello\"");
    }

    #[test]
    fn query_with_plus_as_space() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            q: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/search");
        req.set_query(Some("q=hello+world".to_string()));

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        assert_eq!(params.q, "hello world");
    }
}

// ============================================================================
// Security Tests
// ============================================================================

#[cfg(test)]
mod security_tests {
    use super::*;
    use crate::request::Method;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 66666)
    }

    #[test]
    fn json_payload_size_limit() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Data {
            content: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());

        // Create payload larger than DEFAULT_JSON_LIMIT (1MB)
        let large_content = "x".repeat(DEFAULT_JSON_LIMIT + 100);
        let body = format!("{{\"content\": \"{large_content}\"}}");
        req.set_body(Body::Bytes(body.into_bytes()));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        assert!(matches!(
            result,
            Err(JsonExtractError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn json_deeply_nested_object() {
        use serde::Deserialize;

        // Deeply nested structure
        #[derive(Deserialize)]
        struct Level1 {
            #[allow(dead_code)]
            l2: Level2,
        }
        #[derive(Deserialize)]
        struct Level2 {
            #[allow(dead_code)]
            l3: Level3,
        }
        #[derive(Deserialize)]
        struct Level3 {
            #[allow(dead_code)]
            l4: Level4,
        }
        #[derive(Deserialize)]
        struct Level4 {
            #[allow(dead_code)]
            value: i32,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(
            b"{\"l2\":{\"l3\":{\"l4\":{\"value\":42}}}}".to_vec(),
        ));

        let result = futures_executor::block_on(Json::<Level1>::from_request(&ctx, &mut req));
        assert!(result.is_ok());
    }

    #[test]
    fn query_injection_attempt_escaped() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            name: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        // SQL injection attempt - should be treated as literal string
        req.set_query(Some(
            "name=Robert%27%3B%20DROP%20TABLE%20users%3B--".to_string(),
        ));

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        // The value should be preserved as-is (decoded)
        assert_eq!(params.name, "Robert'; DROP TABLE users;--");
    }

    #[test]
    fn path_traversal_attempt() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/files/../../../etc/passwd");
        req.insert_extension(PathParams::from_pairs(vec![(
            "path".to_string(),
            "../../../etc/passwd".to_string(),
        )]));

        let result = futures_executor::block_on(Path::<String>::from_request(&ctx, &mut req));
        let Path(path) = result.unwrap();
        // Path is extracted as-is - application must validate
        assert_eq!(path, "../../../etc/passwd");
    }

    #[test]
    fn json_with_script_tag_xss() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            comment: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        req.set_body(Body::Bytes(
            b"{\"comment\": \"<script>alert('xss')</script>\"}".to_vec(),
        ));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        let Json(data) = result.unwrap();
        // XSS content is preserved as-is - application must sanitize on output
        assert_eq!(data.comment, "<script>alert('xss')</script>");
    }

    #[test]
    fn json_content_type_case_insensitive() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            value: i32,
        }

        // Test various case combinations
        for content_type in &[
            "APPLICATION/JSON",
            "Application/Json",
            "application/JSON",
            "APPLICATION/json",
        ] {
            let ctx = test_context();
            let mut req = Request::new(Method::Post, "/test");
            req.headers_mut()
                .insert("content-type", content_type.as_bytes().to_vec());
            req.set_body(Body::Bytes(b"{\"value\": 42}".to_vec()));

            let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
            assert!(result.is_ok(), "Failed for content-type: {}", content_type);
        }
    }

    #[test]
    fn json_wrong_content_type_variants() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Data {
            value: i32,
        }

        // These should all be rejected
        for content_type in &[
            "text/json",
            "text/plain",
            "application/xml",
            "application/x-json",
        ] {
            let ctx = test_context();
            let mut req = Request::new(Method::Post, "/test");
            req.headers_mut()
                .insert("content-type", content_type.as_bytes().to_vec());
            req.set_body(Body::Bytes(b"{\"value\": 42}".to_vec()));

            let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
            assert!(
                matches!(result, Err(JsonExtractError::UnsupportedMediaType { .. })),
                "Should reject content-type: {}",
                content_type
            );
        }
    }

    #[test]
    fn json_content_type_rejects_near_miss_types() {
        use serde::Deserialize;

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Data {
            value: i32,
        }

        // These look like JSON but are different formats — must be rejected
        for content_type in &[
            "application/jsonl",
            "application/json-seq",
            "application/json-patch",
            "application/jsonlines",
        ] {
            let ctx = test_context();
            let mut req = Request::new(Method::Post, "/test");
            req.headers_mut()
                .insert("content-type", content_type.as_bytes().to_vec());
            req.set_body(Body::Bytes(b"{\"value\": 42}".to_vec()));

            let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
            assert!(
                matches!(result, Err(JsonExtractError::UnsupportedMediaType { .. })),
                "Should reject content-type: {}",
                content_type
            );
        }

        // But application/json with parameters is still valid
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json; charset=utf-8".to_vec());
        req.set_body(Body::Bytes(b"{\"value\": 42}".to_vec()));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        assert!(
            result.is_ok(),
            "application/json with charset parameter should be accepted"
        );

        // Vendor JSON types should also be accepted
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/vnd.api+json".to_vec());
        req.set_body(Body::Bytes(b"{\"value\": 42}".to_vec()));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        assert!(
            result.is_ok(),
            "application/vnd.api+json should be accepted"
        );
    }

    #[test]
    fn form_untyped_values_preserve_last_scalar_and_bracketed_array_order() {
        let value =
            deserialize_form::<serde_json::Value>("name=first&name=last&tag[]=red&tag[]=blue")
                .unwrap();
        assert_eq!(
            value,
            serde_json::json!({"name": "last", "tag": ["red", "blue"]})
        );
    }

    #[test]
    fn form_respects_context_body_limit_for_buffered_and_streamed_bodies() {
        type Fields = std::collections::HashMap<String, String>;

        for limit in [6, 7] {
            let bodies = [
                Body::Bytes(b"name=ok".to_vec()),
                Body::streaming(asupersync::stream::iter(vec![
                    Ok(b"name=".to_vec()),
                    Ok(b"ok".to_vec()),
                ])),
            ];
            for body in bodies {
                let ctx = RequestContext::with_body_limit(asupersync::Cx::for_testing(), 1, limit);
                let mut req = Request::new(Method::Post, "/form");
                req.headers_mut().insert(
                    "content-type",
                    b"application/x-www-form-urlencoded".to_vec(),
                );
                req.set_body(body);

                let result =
                    futures_executor::block_on(Form::<Fields>::from_request(&ctx, &mut req));
                if limit == 7 {
                    assert_eq!(result.unwrap().0["name"], "ok");
                } else {
                    let error = result.unwrap_err();
                    assert!(matches!(
                        &error.kind,
                        FormExtractErrorKind::PayloadTooLarge { size: 7, limit: 6 }
                    ));
                    assert_eq!(
                        error.into_response().status(),
                        crate::response::StatusCode::PAYLOAD_TOO_LARGE
                    );
                }
            }
        }
    }

    #[test]
    fn form_url_decode_handles_multibyte_utf8() {
        // %C3%A9 is the UTF-8 encoding of "é"
        let decoded = percent_decode("caf%C3%A9");
        assert_eq!(decoded, "café");

        // Japanese: %E6%97%A5%E6%9C%AC = "日本"
        let decoded = percent_decode("%E6%97%A5%E6%9C%AC");
        assert_eq!(decoded, "日本");

        // Plus sign and mixed
        let decoded = percent_decode("hello+w%C3%B6rld");
        assert_eq!(decoded, "hello wörld");

        // ASCII only
        let decoded = percent_decode("hello+world");
        assert_eq!(decoded, "hello world");
    }

    #[test]
    fn query_null_byte_handling() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Params {
            name: String,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/test");
        // Percent-encoded null byte
        req.set_query(Some("name=test%00value".to_string()));

        let result = futures_executor::block_on(Query::<Params>::from_request(&ctx, &mut req));
        let Query(params) = result.unwrap();
        // Null byte should be decoded
        assert_eq!(params.name, "test\0value");
    }

    #[test]
    fn path_with_null_byte() {
        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/files/test");
        req.insert_extension(PathParams::from_pairs(vec![(
            "filename".to_string(),
            "test\0.txt".to_string(),
        )]));

        let result = futures_executor::block_on(Path::<String>::from_request(&ctx, &mut req));
        let Path(filename) = result.unwrap();
        assert_eq!(filename, "test\0.txt");
    }

    #[test]
    fn json_number_precision() {
        use serde::Deserialize;

        #[derive(Deserialize, PartialEq, Debug)]
        struct Data {
            big_int: i64,
            float_val: f64,
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.headers_mut()
            .insert("content-type", b"application/json".to_vec());
        // Large number that fits in i64 but not in f64 without precision loss
        req.set_body(Body::Bytes(
            b"{\"big_int\": 9007199254740993, \"float_val\": 3.141592653589793}".to_vec(),
        ));

        let result = futures_executor::block_on(Json::<Data>::from_request(&ctx, &mut req));
        let Json(data) = result.unwrap();
        assert_eq!(data.big_int, 9007199254740993_i64);
        assert!((data.float_val - std::f64::consts::PI).abs() < 0.0000001);
    }
}

#[cfg(test)]
mod valid_tests {
    use super::*;
    use crate::error::ValidationErrors;
    use crate::request::Method;
    use crate::validation::Validate;

    fn test_context() -> RequestContext {
        let cx = asupersync::Cx::for_testing();
        RequestContext::new(cx, 12345)
    }

    // Implement Validate for String (for testing purposes)
    impl Validate for String {
        fn validate(&self) -> Result<(), Box<ValidationErrors>> {
            if self.is_empty() {
                let mut errors = ValidationErrors::new();
                errors.push(crate::error::ValidationError::new(
                    crate::error::error_types::STRING_TOO_SHORT,
                    crate::error::loc::body(),
                ));
                Err(Box::new(errors))
            } else if self.len() > 100 {
                let mut errors = ValidationErrors::new();
                errors.push(crate::error::ValidationError::new(
                    crate::error::error_types::STRING_TOO_LONG,
                    crate::error::loc::body(),
                ));
                Err(Box::new(errors))
            } else {
                Ok(())
            }
        }
    }

    // Mock extractor for testing
    struct MockExtractor(String);

    impl Deref for MockExtractor {
        type Target = String;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl FromRequest for MockExtractor {
        type Error = HttpError;

        async fn from_request(
            _ctx: &RequestContext,
            req: &mut Request,
        ) -> Result<Self, Self::Error> {
            let body = req.take_body();
            let bytes = body.into_bytes();
            let s = String::from_utf8(bytes).map_err(|_| HttpError::bad_request())?;
            Ok(MockExtractor(s))
        }
    }

    #[test]
    fn valid_deref() {
        let valid = Valid(42i32);
        assert_eq!(*valid, 42);
    }

    #[test]
    fn valid_into_inner() {
        let valid = Valid("hello".to_string());
        assert_eq!(valid.into_inner(), "hello");
    }

    #[test]
    fn valid_extract_and_validate_success() {
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.set_body(Body::Bytes(b"valid string".to_vec()));

        let result =
            futures_executor::block_on(Valid::<MockExtractor>::from_request(&ctx, &mut req));
        assert!(result.is_ok());
        let Valid(MockExtractor(inner)) = result.unwrap();
        assert_eq!(inner, "valid string");
    }

    #[test]
    fn valid_extract_validation_fails_empty() {
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        req.set_body(Body::Bytes(b"".to_vec()));

        let result =
            futures_executor::block_on(Valid::<MockExtractor>::from_request(&ctx, &mut req));
        assert!(matches!(result, Err(ValidExtractError::Validation(_))));
    }

    #[test]
    fn valid_extract_validation_fails_too_long() {
        let ctx = test_context();
        let mut req = Request::new(Method::Post, "/test");
        // Create a string longer than 100 characters
        let long_string = "a".repeat(101);
        req.set_body(Body::Bytes(long_string.into_bytes()));

        let result =
            futures_executor::block_on(Valid::<MockExtractor>::from_request(&ctx, &mut req));
        assert!(matches!(result, Err(ValidExtractError::Validation(_))));
    }

    #[test]
    fn valid_extract_error_display() {
        let extract_err: ValidExtractError<HttpError> =
            ValidExtractError::Extract(HttpError::bad_request());
        let display = format!("{}", extract_err);
        assert!(display.contains("Extraction failed"));

        let validation_err: ValidExtractError<HttpError> =
            ValidExtractError::Validation(Box::new(ValidationErrors::new()));
        let display = format!("{}", validation_err);
        assert!(display.contains("validation error"));
    }

    #[test]
    fn valid_header_and_cookie_errors_identify_the_named_input() {
        struct ExampleHeader;
        impl HeaderName for ExampleHeader {
            const NAME: &'static str = "x-example";
        }
        struct ExampleCookie;
        impl CookieName for ExampleCookie {
            const NAME: &'static str = "example";
        }

        let ctx = test_context();
        let mut req = Request::new(Method::Get, "/");
        req.headers_mut().insert("x-example", vec![b'a'; 101]);
        req.headers_mut().insert(
            "cookie",
            format!("example={}", "a".repeat(101)).into_bytes(),
        );
        let header = futures_executor::block_on(
            Valid::<NamedHeader<String, ExampleHeader>>::from_request(&ctx, &mut req),
        );
        let Err(ValidExtractError::Validation(errors)) = header else {
            panic!("expected a header validation error");
        };
        assert_eq!(
            errors.errors[0].loc,
            vec![
                crate::error::LocItem::field("header"),
                crate::error::LocItem::field("x-example")
            ]
        );
        let cookie = futures_executor::block_on(
            Valid::<Cookie<String, ExampleCookie>>::from_request(&ctx, &mut req),
        );
        let Err(ValidExtractError::Validation(errors)) = cookie else {
            panic!("expected a cookie validation error");
        };
        assert_eq!(
            errors.errors[0].loc,
            vec![
                crate::error::LocItem::field("cookie"),
                crate::error::LocItem::field("example")
            ]
        );
    }
}
