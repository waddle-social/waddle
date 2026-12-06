//! Minimal span-error telemetry helper shared across storage and domain crates.

/// Mark the current tracing span as failed so it matches Tempo
/// `status=error` queries (#1428).
///
/// The single home for the server-side idiom: every warn-level failure site
/// marks its span through this helper. The protocol crate records the reserved
/// `otel.status_code` tracing field instead, avoiding a dependency on the
/// production OpenTelemetry tracing layer.
pub fn mark_span_error(description: &'static str) {
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    tracing::Span::current().set_status(opentelemetry::trace::Status::error(description));
}
