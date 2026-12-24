// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! OpenTelemetry spans for the `Control` requests jjfsd answers.
//!
//! jj-daemon sends each `SnapshotRequest` and `CheckoutRequest` with the trace
//! context of the jj command it serves (`ControlFromDaemon.trace_context`).
//! jjfsd answers the request in a span of that trace (`request_span`) and
//! sends its `VfsObjects` calls with that span's `traceparent`
//! (`with_trace_context`), so jj-daemon's spans for them join the trace
//! too.
//!
//! Spans leave the process only when `OTEL_EXPORTER_OTLP_ENDPOINT` (or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) names an OTLP/HTTP collector
//! ([`otlp_layer`]), and then only the spans of this module: a span elsewhere
//! may record a path or other data that must not leave the machine. The
//! exporter has no TLS, so an `https://` endpoint is refused with a warning
//! rather than failing quietly: the collector is meant to run on the same
//! machine. `OTEL_RESOURCE_ATTRIBUTES` is added to the exported resource.
//!
//! Run jjfsd with `OTEL_TRACES_SAMPLER=parentbased_always_off`: it then only
//! continues the trace of a jj command. Without it, a request that names no
//! trace, such as that of a background snapshot when jj-daemon doesn't trace
//! it, starts a trace of its own.
//!
//! An exported span carries its name, the request's kind and id, how the
//! request failed (a kind, never the message, which may hold a path), and how
//! long it was busy and idle.
//!
//! A call takes the current *OpenTelemetry* context, not that of the current
//! `tracing` span. The exporter's layer sets it while one of this module's
//! spans is entered, and does not see other spans. Those normally exist only
//! when `RUST_LOG` turns them on for the log, so with the `tracing` span's
//! context a span around jjfsd's calls would cut them out of the trace only
//! while someone debugs with `RUST_LOG`. A task that makes calls must take the
//! context along: `opentelemetry::context::FutureExt::with_current_context`.
//!
//! At exit, a collector that accepts the connection and then stalls holds
//! jjfsd up for the SDK's shutdown timeout, 5 s ([`TracerGuard`]). The mount is
//! gone by then.

use std::collections::HashMap;

use opentelemetry::propagation::Extractor;
use opentelemetry::propagation::Injector;
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use tonic::metadata::MetadataKey;
use tonic::metadata::MetadataMap;
use tonic::metadata::MetadataValue;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;

/// Sends the spans that are left when dropped: drop it once the runtime is
/// gone, as the exporter blocks, for up to 5 s if the collector stalls.
pub struct TracerGuard(opentelemetry_sdk::trace::SdkTracerProvider);

impl Drop for TracerGuard {
    fn drop(&mut self) {
        if let Err(error) = self.0.shutdown() {
            tracing::warn!(%error, "could not send the last spans");
        }
    }
}

/// The layer that exports this module's spans over OTLP/HTTP, and its guard,
/// if `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`
/// is set.
pub fn otlp_layer<S>() -> Option<(impl Layer<S>, TracerGuard)>
where
    S: tracing::Subscriber + for<'span> LookupSpan<'span>,
{
    let configured = [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    if !configured {
        return None;
    }
    if let Some(variable) = https_endpoint(|name| std::env::var(name).ok()) {
        // Before the subscriber is set up, so not through `tracing`.
        eprintln!(
            "jjfsd: not exporting spans: {variable} is an https:// endpoint, and only http:// is \
             supported; run a collector on this machine and point OTEL_EXPORTER_OTLP_ENDPOINT at \
             it"
        );
        return None;
    }
    let exporter = match opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
    {
        Ok(exporter) => exporter,
        Err(_) => {
            // Before the subscriber is set up, so not through `tracing`.
            // Without the error's text: it quotes an endpoint it can't parse,
            // which may hold a credential.
            eprintln!(
                "jjfsd: not exporting spans: can't set up the exporter; check the \
                 OTEL_EXPORTER_OTLP_* variables"
            );
            return None;
        }
    };
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            opentelemetry_sdk::Resource::builder()
                .with_service_name("jjfsd")
                .build(),
        )
        .build();
    let layer = tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("jjfsd"))
        .with_location(false)
        .with_threads(false)
        .with_target(false)
        .with_filter(export_filter());
    Some((layer, TracerGuard(provider)))
}

/// The variable that sets the OTLP endpoint, if it is an `https://` one, which
/// the exporter cannot reach (it is built without TLS). The name and not the
/// value, which may hold a credential, for the warning. `var` reads the
/// environment.
fn https_endpoint(var: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let (name, value) = [
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ]
    .into_iter()
    .filter_map(|name| Some((name, var(name)?)))
    .find(|(_, value)| !value.is_empty())?;
    value
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("https://")
        .then_some(name)
}

/// Lets through what [`exported`] does. The level hint is for records of the
/// `log` crate: `init()` takes `log`'s maximum level from it, and without one,
/// fuser's `log::debug!` for each FUSE request would go through the subscriber
/// once spans are exported.
fn export_filter<S>() -> impl tracing_subscriber::layer::Filter<S> {
    tracing_subscriber::filter::filter_fn(exported).with_max_level_hint(tracing::Level::INFO)
}

/// Whether spans and events of this kind may leave the process: only this
/// module's spans.
fn exported(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.is_span() && metadata.target() == module_path!()
}

/// The span in which jjfsd answers the `Control` request `request_id`, a
/// `snapshot` or a `checkout`: a child of the span `trace_context` names, if
/// it names a valid one.
pub(crate) fn request_span(
    kind: &'static str,
    request_id: u64,
    trace_context: &HashMap<String, String>,
) -> tracing::Span {
    let span = tracing::info_span!(
        "control request",
        control.request = kind,
        control.request_id = request_id,
        error.type = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
    );
    let parent = TraceContextPropagator::new().extract(&CarrierExtractor(trace_context));
    if parent.span().span_context().is_valid() {
        let _ = span.set_parent(parent);
    }
    span
}

/// Marks `span` as failed. `kind` tells how, without the message, which may
/// hold a path.
pub(crate) fn record_failure(span: &tracing::Span, kind: &'static str) {
    span.record("error.type", kind);
    span.record("otel.status_code", "ERROR");
}

/// A `tonic` interceptor that adds the current trace context to the request,
/// if there is one (see the module documentation).
pub(crate) fn with_trace_context(
    mut request: tonic::Request<()>,
) -> Result<tonic::Request<()>, tonic::Status> {
    inject_current_context(request.metadata_mut());
    Ok(request)
}

/// The type of [`with_trace_context`], for the clients that use it.
pub(crate) type TraceContextInterceptor =
    fn(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status>;

fn inject_current_context(metadata: &mut MetadataMap) {
    let context = opentelemetry::Context::current();
    if !context.span().span_context().is_valid() {
        return;
    }
    TraceContextPropagator::new().inject_context(&context, &mut MetadataInjector(metadata));
}

struct CarrierExtractor<'a>(&'a HashMap<String, String>);

impl Extractor for CarrierExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}

struct MetadataInjector<'a>(&'a mut MetadataMap);

impl Injector for MetadataInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(key), Ok(value)) = (
            MetadataKey::from_bytes(key.as_bytes()),
            MetadataValue::try_from(value.as_str()),
        ) {
            self.0.insert(key, value);
        }
    }
}

/// Runs `run` with `subscriber`, which then gets every line of it.
///
/// With only one subscriber in the process, a line that another test's thread
/// reaches first is off for all of them: tracing asks only the subscriber of
/// that thread. So there is a second one here.
#[cfg(test)]
pub(crate) fn with_test_subscriber<T>(
    subscriber: impl Into<tracing::Dispatch>,
    run: impl FnOnce() -> T,
) -> T {
    let subscriber = subscriber.into();
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    tracing::dispatcher::with_default(&subscriber, run)
}

#[cfg(test)]
mod tests {
    use opentelemetry::trace::SpanId;
    use opentelemetry::trace::TraceId;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    fn carrier(traceparent: &str) -> HashMap<String, String> {
        HashMap::from([("traceparent".to_owned(), traceparent.to_owned())])
    }

    /// The request's span continues jj-daemon's trace, its calls carry the
    /// request span's context, and nothing but that span is exported.
    #[test]
    fn requests_continue_jj_daemons_trace() {
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry().with(
            tracing_opentelemetry::layer()
                .with_tracer(provider.tracer("test"))
                .with_filter(export_filter()),
        );
        let sent = with_test_subscriber(subscriber, || {
            request_span("snapshot", 7, &carrier(TRACEPARENT)).in_scope(|| {
                tracing::info_span!(target: "jjfsd::snapshot", "walk", path = "secret/file")
                    .in_scope(|| {});
                tracing::info!("not sent");
                with_trace_context(tonic::Request::new(())).unwrap()
            })
        });
        provider.force_flush().unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        let names: Vec<_> = spans.iter().map(|span| span.name.as_ref()).collect();
        assert_eq!(names, ["control request"]);
        let span = &spans[0];
        assert!(span.events.is_empty(), "{:?}", span.events);
        assert_eq!(
            span.span_context.trace_id(),
            TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap()
        );
        assert_eq!(
            span.parent_span_id,
            SpanId::from_hex("00f067aa0ba902b7").unwrap()
        );
        let traceparent = sent
            .metadata()
            .get("traceparent")
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            traceparent,
            format!(
                "00-{}-{}-01",
                span.span_context.trace_id(),
                span.span_context.span_id()
            )
        );
    }

    /// With a span of another module around a call, which `RUST_LOG` can turn
    /// on for the log, the call still carries the request span's context.
    #[test]
    fn a_span_that_only_the_log_sees_does_not_hide_the_trace() {
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
        // The layers of `main`, with `RUST_LOG=trace`.
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::sink)
                    .with_filter(tracing_subscriber::EnvFilter::new("trace")),
            )
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(provider.tracer("test"))
                    .with_filter(export_filter()),
            );
        let sent = with_test_subscriber(subscriber, || {
            request_span("snapshot", 7, &carrier(TRACEPARENT)).in_scope(|| {
                tracing::info_span!(target: "jjfsd::snapshot", "walk")
                    .in_scope(|| with_trace_context(tonic::Request::new(())).unwrap())
            })
        });
        let traceparent = sent.metadata().get("traceparent").unwrap();
        assert!(
            traceparent
                .to_str()
                .unwrap()
                .starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"),
            "{traceparent:?}"
        );
    }

    /// Exporting spans doesn't turn on the levels that `RUST_LOG` leaves off.
    #[test]
    fn exporting_keeps_debug_and_trace_off() {
        use tracing::Subscriber as _;

        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_filter(tracing_subscriber::EnvFilter::new("error")),
            )
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(provider.tracer("test"))
                    .with_filter(export_filter()),
            );
        assert_eq!(
            subscriber.max_level_hint(),
            Some(tracing::level_filters::LevelFilter::INFO)
        );
    }

    /// Without a valid trace context, the request's span starts a trace of its
    /// own, and outside any trace a call carries nothing.
    #[test]
    fn a_missing_or_malformed_context_starts_no_trace_of_jj_daemons() {
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        with_test_subscriber(subscriber, || {
            for trace_context in [HashMap::new(), carrier("00-not-a-trace-01")] {
                request_span("checkout", 1, &trace_context).in_scope(|| {});
            }
        });
        provider.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 2);
        for span in &spans {
            assert!(span.span_context.is_valid());
            assert_eq!(span.parent_span_id, SpanId::INVALID);
        }
        assert_ne!(
            spans[0].span_context.trace_id(),
            spans[1].span_context.trace_id()
        );
        let request = with_trace_context(tonic::Request::new(())).unwrap();
        assert!(request.metadata().is_empty(), "{:?}", request.metadata());
    }

    /// An `https://` endpoint is refused (the exporter has no TLS); the
    /// traces-specific variable wins over the general one, as in the SDK.
    #[test]
    fn https_endpoints_are_refused() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert_eq!(https_endpoint(env(&[])), None);
        assert_eq!(
            https_endpoint(env(&[(
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "http://localhost:4318"
            )])),
            None
        );
        assert_eq!(
            https_endpoint(env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector")])),
            Some("OTEL_EXPORTER_OTLP_ENDPOINT")
        );
        assert_eq!(
            https_endpoint(env(&[
                (
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                    "http://localhost:4318/v1/traces"
                ),
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector"),
            ])),
            None
        );
    }
}
