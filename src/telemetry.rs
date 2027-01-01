//! Opt-in traces. cm's own spans contain lifecycle identifiers and outcomes,
//! never packets, command lines, report bodies or error messages. Worker
//! spans retain their original attributes except for runner-owned labels.

mod exports;
#[cfg(target_os = "linux")]
pub(crate) mod host;
mod relay;

use std::cell::Cell;
use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use http::{HeaderMap, HeaderValue, Uri};
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::{
    FutureExt, Span as _, SpanBuilder, SpanContext, SpanId, Status, TraceContextExt, TraceId,
    Tracer, TracerProvider,
};
use opentelemetry::{Context, Key, KeyValue};
use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;
use opentelemetry_otlp::{
    ExporterBuildError, OTEL_EXPORTER_OTLP_TIMEOUT, OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT,
    OTEL_EXPORTER_OTLP_TRACES_TIMEOUT, Protocol, SpanExporter, WithExportConfig, WithHttpConfig,
    WithTonicConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::runtime::Tokio;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{IdGenerator, RandomIdGenerator, SdkTracer, SdkTracerProvider};
use percent_encoding::{CONTROLS, utf8_percent_encode};

use crate::api::types::{CardKind, ClaimReply, Problem, RevisionBody, Usage, VerdictWord};
use crate::error::Error;
use crate::id::Id;
use crate::setup;
use crate::spawn::Spec;

pub(crate) use exports::Exported;

const TRACEPARENT_HEADER: &str = "traceparent";
const TRACESTATE_HEADER: &str = "tracestate";
const TRACEPARENT: &str = "TRACEPARENT";
const TRACESTATE: &str = "TRACESTATE";
const RESOURCE_ATTRIBUTES: &str = "OTEL_RESOURCE_ATTRIBUTES";
const ACCOUNT: &str = "CM_TRACE_ACCOUNT";
const START: &str = "CM_TRACE_START";
const EPOCH: &str = "cm.epoch";
const WORK_CARD: &str = "cm.work_card";
const LAUNCH_ID: &str = "cm.launch_id";
const CARD: &str = "cm.card";
const REQUESTED_CARD: &str = "cm.requested_card";
const LANE: &str = "cm.lane";
const ACCOUNT_KEY: &str = "cm.account";
/// The loop's `[telemetry]`, passed to the cm processes it starts: the endpoint, and the path of
/// the headers file, never its contents.
const SETTINGS_ENDPOINT: &str = "CM_TRACES_ENDPOINT";
const SETTINGS_HEADERS: &str = "CM_TRACES_HEADERS_FILE";

struct Target {
    endpoint: Uri,
    transport: Transport,
    source: Source,
}

/// Where the exporter's endpoint and headers came from.
enum Source {
    /// The `OTEL_*` variables, whose headers the SDK and the relay read.
    Environment,
    /// The runner settings' `[telemetry]`.
    Settings {
        headers_file: Option<PathBuf>,
        headers: HeaderMap,
    },
}

/// `[telemetry]` in the runner settings: where traces go when no `OTEL_*` endpoint is set.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    traces_endpoint: String,
    /// A file only its owner can read, holding one `Name=value` header per line.
    headers_file: Option<PathBuf>,
}

/// `[telemetry]` with its headers file read.
pub struct Configured {
    endpoint: String,
    headers: Option<(PathBuf, HeaderMap)>,
}

impl Settings {
    /// Reads the headers file, a relative path starting at `base`, the settings file's folder.
    pub fn load(self, base: &Path) -> Result<Configured, Error> {
        let headers = match self.headers_file {
            Some(file) => {
                // The workers the loop starts run in other folders.
                let file = base.join(file);
                let file = std::path::absolute(&file).map_err(|e| Error::io(&file, e))?;
                let headers = read_headers(&file).map_err(|problems| {
                    Error::Input(format!(
                        "[telemetry] headers_file {}: {}",
                        file.display(),
                        listed(&problems)
                    ))
                })?;
                Some((file, headers))
            }
            None => None,
        };
        Ok(Configured {
            endpoint: self.traces_endpoint,
            headers,
        })
    }
}

impl Configured {
    /// What the loop that started this process passed on.
    fn inherited() -> Result<Option<Self>, ConfigError> {
        let Some(endpoint) = setting(SETTINGS_ENDPOINT)? else {
            return Ok(None);
        };
        let headers = match env::var_os(SETTINGS_HEADERS).filter(|path| !path.is_empty()) {
            Some(file) => {
                let file = PathBuf::from(file);
                let headers = read_headers(&file)
                    .map_err(|problems| ConfigError::Headers(file.clone(), problems))?;
                Some((file, headers))
            }
            None => None,
        };
        Ok(Some(Self { endpoint, headers }))
    }
}

/// What is wrong with a headers file. None of them carries a header's value.
#[derive(Debug)]
pub enum HeadersProblem {
    Read(std::io::Error),
    /// Its mode lets someone other than its owner read it, or anyone run it.
    Mode(u32),
    NoEquals(usize),
    Name(usize),
    Value(usize),
}

impl std::fmt::Display for HeadersProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(error) => write!(f, "{error}"),
            Self::Mode(mode) => write!(f, "mode {mode:04o} is wider than 0600"),
            Self::NoEquals(line) => write!(f, "line {line}: not Name=value"),
            Self::Name(line) => write!(f, "line {line}: not a header name"),
            Self::Value(line) => write!(f, "line {line}: not a header value"),
        }
    }
}

fn listed(problems: &[HeadersProblem]) -> String {
    let problems: Vec<_> = problems.iter().map(ToString::to_string).collect();
    problems.join(", ")
}

/// One `Name=value` header per line, blank lines skipped, from a file whose mode is at most
/// 0600. Every problem is reported, by line number.
fn read_headers(path: &Path) -> Result<HeaderMap, Vec<HeadersProblem>> {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    let mut file = std::fs::File::open(path).map_err(|e| vec![HeadersProblem::Read(e)])?;
    let mode = file
        .metadata()
        .map_err(|e| vec![HeadersProblem::Read(e)])?
        .permissions()
        .mode()
        & 0o7777;
    let mut problems = Vec::new();
    if mode & !0o600 != 0 {
        problems.push(HeadersProblem::Mode(mode));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| vec![HeadersProblem::Read(e)])?;
    let mut headers = HeaderMap::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            problems.push(HeadersProblem::NoEquals(number));
            continue;
        };
        let name = http::HeaderName::from_bytes(name.trim().as_bytes());
        let value = HeaderValue::from_str(value.trim());
        // Their errors say only which part failed to parse, which the problem names.
        match (name, value) {
            (Ok(name), Ok(mut value)) => {
                value.set_sensitive(true);
                headers.insert(name, value);
            }
            (Err(_), _) => problems.push(HeadersProblem::Name(number)),
            (_, Err(_)) => problems.push(HeadersProblem::Value(number)),
        }
    }
    match problems.is_empty() {
        true => Ok(headers),
        false => Err(problems),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Grpc,
    HttpProtobuf,
    HttpJson,
}

#[derive(Debug)]
enum ConfigError {
    NonUnicode(&'static str),
    Endpoint(http::uri::InvalidUri),
    EndpointParts(http::uri::InvalidUriParts),
    EndpointScheme,
    EndpointCredentials,
    Protocol,
    Runtime(std::io::Error),
    HttpClient(reqwest::Error),
    GrpcClient(tonic::transport::Error),
    Listener(std::io::Error),
    Exporter(ExporterBuildError),
    Headers(PathBuf, Vec<HeadersProblem>),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonUnicode(name) => write!(f, "{name} must be Unicode"),
            Self::Endpoint(error) => write!(f, "invalid OTLP trace endpoint: {error}"),
            Self::EndpointParts(error) => write!(f, "invalid OTLP trace endpoint: {error}"),
            Self::EndpointScheme => f.write_str("the OTLP endpoint needs an http or https URL"),
            Self::EndpointCredentials => {
                f.write_str("use OTLP headers for credentials instead of URL user info")
            }
            Self::Protocol => f.write_str("OTLP traces support grpc, http/protobuf and http/json"),
            Self::Runtime(error) => write!(f, "could not start the OTLP runtime: {error}"),
            Self::HttpClient(error) => write!(f, "could not build the OTLP HTTP client: {error}"),
            Self::GrpcClient(error) => write!(f, "could not build the OTLP gRPC client: {error}"),
            Self::Listener(error) => write!(f, "could not listen on loopback: {error}"),
            // The SDK may include the configured URL in a configuration error.
            Self::Exporter(ExporterBuildError::InvalidConfiguration(_)) => {
                f.write_str("invalid OTLP exporter configuration")
            }
            Self::Exporter(ExporterBuildError::InternalFailure(reason)) => f.write_str(reason),
            Self::Headers(path, problems) => {
                write!(
                    f,
                    "{SETTINGS_HEADERS} {}: {}",
                    path.display(),
                    listed(problems)
                )
            }
        }
    }
}

fn setting(name: &'static str) -> Result<Option<String>, ConfigError> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .into_string()
                .map_err(|_| ConfigError::NonUnicode(name))
        })
        .transpose()
}

fn signal(traces: &'static str, common: &'static str) -> Result<Option<String>, ConfigError> {
    match setting(traces)? {
        Some(value) => Ok(Some(value)),
        None => setting(common),
    }
}

fn inherited(name: &str) -> Option<String> {
    env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

impl Target {
    /// From the `OTEL_*` variables, else from `configured`, else from what the loop passed on.
    fn read(configured: Option<Configured>) -> Result<Option<Self>, ConfigError> {
        let specific = setting("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")?;
        let (endpoint, common, source) = match specific {
            Some(endpoint) => (endpoint, false, Source::Environment),
            None => match setting("OTEL_EXPORTER_OTLP_ENDPOINT")? {
                Some(endpoint) => (endpoint, true, Source::Environment),
                None => {
                    let configured = match configured {
                        Some(configured) => configured,
                        None => match Configured::inherited()? {
                            Some(configured) => configured,
                            None => return Ok(None),
                        },
                    };
                    let (headers_file, headers) = configured.headers.unzip();
                    let source = Source::Settings {
                        headers_file,
                        headers: headers.unwrap_or_default(),
                    };
                    (configured.endpoint, false, source)
                }
            },
        };
        let transport = match signal(
            "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
            "OTEL_EXPORTER_OTLP_PROTOCOL",
        )?
        .as_deref()
        {
            None | Some("http/protobuf") => Transport::HttpProtobuf,
            Some("http/json") => Transport::HttpJson,
            Some("grpc") => Transport::Grpc,
            Some(_) => return Err(ConfigError::Protocol),
        };
        let mut endpoint: Uri = endpoint.parse().map_err(ConfigError::Endpoint)?;
        if !matches!(endpoint.scheme_str(), Some("http" | "https")) || endpoint.host().is_none() {
            return Err(ConfigError::EndpointScheme);
        }
        if endpoint
            .authority()
            .is_some_and(|part| part.as_str().contains('@'))
        {
            return Err(ConfigError::EndpointCredentials);
        }
        if common && transport != Transport::Grpc {
            let mut path = format!("{}/v1/traces", endpoint.path().trim_end_matches('/'));
            if let Some(query) = endpoint.query() {
                path.push('?');
                path.push_str(query);
            }
            let mut parts = endpoint.into_parts();
            parts.path_and_query = Some(path.parse().map_err(ConfigError::Endpoint)?);
            endpoint = Uri::from_parts(parts).map_err(ConfigError::EndpointParts)?;
        }
        Ok(Some(Self {
            endpoint,
            transport,
            source,
        }))
    }

    /// The address as a log may show it: a query can hold a token.
    fn shown(&self) -> String {
        let mut shown = self.endpoint.to_string();
        shown.truncate(shown.find('?').unwrap_or(shown.len()));
        shown
    }

    fn provider(&self, reader: &exports::Reader) -> Result<SdkTracerProvider, ConfigError> {
        let report = exports::Report {
            address: self.shown(),
            reader: Arc::clone(reader),
        };
        // Both SDK builders import OTLP headers from the environment, even with
        // explicit metadata or client defaults. Use the relay's transport for a
        // settings endpoint so that only its file can supply headers.
        if let Source::Settings { .. } = self.source {
            return relay::settings_exporter(self)
                .map(|exporter| tracer_provider(exporter, report));
        }
        let builder = SpanExporter::builder();
        match self.transport {
            Transport::Grpc => {
                let builder = builder
                    .with_tonic()
                    .with_endpoint(self.endpoint.to_string());
                if self.endpoint.scheme_str() == Some("https") {
                    builder
                        .with_tls_config(ClientTlsConfig::new().with_enabled_roots())
                        .build()
                } else {
                    builder.build()
                }
            }
            transport => {
                // Keep the SDK's request timeout and bind both the trace and any
                // configured headers to the collector the operator configured.
                builder
                    .with_http()
                    .with_http_client(http_client()?)
                    .with_protocol(if transport == Transport::HttpJson {
                        Protocol::HttpJson
                    } else {
                        Protocol::HttpBinary
                    })
                    .with_endpoint(self.endpoint.to_string())
                    .build()
            }
        }
        .map(|exporter| tracer_provider(exporter, report))
        .map_err(ConfigError::Exporter)
    }
}

fn timeout() -> Duration {
    [
        OTEL_EXPORTER_OTLP_TRACES_TIMEOUT,
        OTEL_EXPORTER_OTLP_TIMEOUT,
    ]
    .into_iter()
    .find_map(|key| env::var(key).ok()?.parse().ok().map(Duration::from_millis))
    .unwrap_or(OTEL_EXPORTER_OTLP_TIMEOUT_DEFAULT)
}

fn http_client() -> Result<reqwest::Client, ConfigError> {
    reqwest::Client::builder()
        .no_gzip()
        .timeout(timeout())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(ConfigError::HttpClient)
}

struct Tracing {
    tracer: SdkTracer,
    // Samples like `tracer` but exports nothing, so a span's context can be
    // read before it is known whether the span will be sent.
    reserver: SdkTracer,
    // Each claim command (including a detached worker) handles one launch, but for one that
    // runs each of its launches in `next_launch`.
    root: OnceLock<SpanContext>,
    runtime: tokio::runtime::Handle,
    target: Arc<Target>,
    reader: exports::Reader,
}

impl Tracing {
    /// The same export, for a launch that has no span yet.
    fn rootless(&self) -> Self {
        Self {
            tracer: self.tracer.clone(),
            reserver: self.reserver.clone(),
            root: OnceLock::new(),
            runtime: self.runtime.clone(),
            target: Arc::clone(&self.target),
            reader: Arc::clone(&self.reader),
        }
    }

    /// What a span or request made in `current` belongs to: cm's own active
    /// span, else the launch this process claims for, else the request's
    /// fallback (such as the current pass), else the inherited trace.
    fn parent(&self, current: &Context, fallback: Option<&ApiParent>) -> Context {
        match self.root.get().or_else(|| fallback.map(|parent| &parent.0)) {
            Some(root)
                if !current.has_active_span() || current.span().span_context().is_remote() =>
            {
                current.with_remote_span_context(root.clone())
            }
            _ => current.clone(),
        }
    }

    fn reserve(&self, parent: &Context) -> SpanContext {
        self.reserver
            .build_with_context(SpanBuilder::from_name("reserved"), parent)
            .span_context()
            .clone()
    }

    fn started(
        &self,
        name: &'static str,
        launch: Launch<'_>,
        began: SystemTime,
        parent: &Context,
    ) -> Context {
        let span = self
            .tracer
            .span_builder(name)
            .with_start_time(began)
            .with_attributes(
                launch
                    .fields()
                    .map(|(key, value)| KeyValue::new(key, value.to_owned())),
            )
            .start_with_context(&self.tracer, parent);
        parent.with_span(span)
    }
}

thread_local! {
    static NEXT: Cell<Option<(TraceId, SpanId)>> = const { Cell::new(None) };
}

/// Gives an exported span the IDs its requests were already sent with. The SDK
/// asks for them while it builds the span, on the thread that set them.
#[derive(Debug, Default)]
struct ReservedIds(RandomIdGenerator);

impl IdGenerator for ReservedIds {
    fn new_trace_id(&self) -> TraceId {
        NEXT.get()
            .map_or_else(|| self.0.new_trace_id(), |(trace, _)| trace)
    }

    fn new_span_id(&self) -> SpanId {
        NEXT.get()
            .map_or_else(|| self.0.new_span_id(), |(_, span)| span)
    }
}

struct Export {
    runtime: tokio::runtime::Runtime,
    provider: SdkTracerProvider,
}

fn tracer_provider(
    exporter: impl opentelemetry_sdk::trace::SpanExporter + 'static,
    report: exports::Report,
) -> SdkTracerProvider {
    let exporter = exports::Reported { exporter, report };
    SdkTracerProvider::builder()
        .with_resource(
            Resource::builder_empty()
                .with_service_name("cm")
                .with_attribute(KeyValue::new("service.version", crate::CLI_VERSION))
                .build(),
        )
        .with_id_generator(ReservedIds::default())
        .with_span_processor(BatchSpanProcessor::builder(exporter, Tokio).build())
        .build()
}

/// A validated inherited trace to forward unchanged when there is no collector.
struct Forward(HeaderMap);

fn tracing(configured: Option<Configured>) -> Result<(Context, Option<Export>), ConfigError> {
    if setting("OTEL_SDK_DISABLED")?.is_some_and(|value| value.eq_ignore_ascii_case("true"))
        || setting("OTEL_TRACES_EXPORTER")?
            .is_some_and(|value| !value.split(',').any(|item| item.trim() == "otlp"))
    {
        return Ok((Context::new().with_value(TracesDisabled), None));
    }
    let inherited = Carrier::inherited();
    let parent = inherited.context(&Context::new());
    let Some(target) = Target::read(configured)? else {
        if parent.has_active_span() {
            // Validate with the propagator, but preserve the caller's version and flags.
            let mut headers = HeaderMap::new();
            inherited.add_headers(&mut headers);
            return Ok((Context::new().with_value(Forward(headers)), None));
        }
        return Ok((Context::new(), None));
    };
    // Git and the harness wait synchronously. Keep the exporter and its timers
    // running independently so completed spans can arrive while a worker is busy.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(ConfigError::Runtime)?;
    let reader = exports::reader(env::var_os(exports::RESULTS));
    let provider = {
        let _runtime = runtime.enter();
        target.provider(&reader)
    };
    let provider = match provider {
        Ok(provider) => provider,
        Err(error) => {
            runtime.shutdown_background();
            return Err(error);
        }
    };
    let tracer = provider.tracer("cm");
    Ok((
        parent.with_value(Tracing {
            tracer,
            reserver: SdkTracerProvider::builder().build().tracer("cm"),
            root: OnceLock::new(),
            runtime: runtime.handle().clone(),
            target: Arc::new(target),
            reader,
        }),
        Some(Export { runtime, provider }),
    ))
}

// Even if the configured exporter failed, workers must still suppress harness logging.
struct TracesDisabled;

/// Runs `future` traced when the `OTEL_*` variables, `configured` or the loop that started this
/// process name a collector.
pub async fn run<T>(configured: Option<Configured>, future: impl Future<Output = T>) -> T {
    let (context, export) = match tracing(configured) {
        Ok(tracing) => tracing,
        Err(error) => {
            crate::run::logging::diagnostic!("cm: OTLP traces disabled: {error}");
            (Context::current_with_value(TracesDisabled), None)
        }
    };
    let result = unattributed(future).with_context(context).await;
    let Some(export) = export else {
        return result;
    };
    // Keep the Tokio reactor running while the SDK drains its batch, including on --once.
    match tokio::task::spawn_blocking(move || {
        let result = export.provider.shutdown();
        export.runtime.shutdown_background();
        result
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => crate::run::logging::diagnostic!("cm: OTLP shutdown: {error}"),
        Err(error) => crate::run::logging::diagnostic!("cm: OTLP shutdown task: {error}"),
    }
    result
}

/// Turns this process into a loop that reads how each export ended: its own from what this
/// returns, its workers' from the files they leave in `dir`. None when it sends no traces.
pub(crate) fn listen(dir: &Path) -> Option<tokio::sync::mpsc::UnboundedReceiver<Exported>> {
    exports::listen(&Context::current().get::<Tracing>()?.reader, dir)
}

fn enabled() -> bool {
    Context::current().get::<Tracing>().is_some()
}

/// The parent for requests outside a launch. Keep it separate from the
/// active span so a launch still starts its own trace or inherits the caller's.
struct ApiParent(SpanContext);

async fn unattributed<T>(future: impl Future<Output = T>) -> T {
    let current = Context::current();
    let context = match current.get::<Tracing>() {
        Some(tracing) if !current.has_active_span() => {
            current.with_value(ApiParent(tracing.reserve(&current)))
        }
        _ => current,
    };
    future.with_context(context).await
}

pub async fn pass<T>(standing: Option<&Id>, future: impl Future<Output = T>) -> T {
    let current = Context::current();
    let (Some(epoch), Some(tracing)) = (standing, current.get::<Tracing>()) else {
        return future.await;
    };
    let span = tracing.tracer.start_with_context("cm.pass", &current);
    let context = current.with_value(ApiParent(span.span_context().clone()));
    let pass = Span(Some(current.with_span(span)));
    pass.text(EPOCH, epoch.as_str());
    future.with_context(context).await
}

/// Runs one of the launches a single command works in turn, whose spans and requests belong to
/// it and not to the launch before.
pub async fn next_launch<T>(future: impl Future<Output = T>) -> T {
    let current = Context::current();
    let context = match current.get::<Tracing>().map(Tracing::rootless) {
        Some(tracing) => current.with_value(tracing),
        None => current,
    };
    unattributed(future).with_context(context).await
}

/// Install any fixed trace headers and tell the client whether it must keep
/// redirects within the API. With a collector, each attempt gets its own headers.
pub fn api_headers(headers: &mut HeaderMap) -> bool {
    let current = Context::current();
    if let Some(Forward(inherited)) = current.get() {
        headers.extend(inherited.clone());
        return true;
    }
    current.get::<Tracing>().is_some()
}

/// A span's context as it travels to another process or waits in a file.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct Carrier(HashMap<String, String>);

impl Carrier {
    fn new(context: &Context) -> Self {
        let mut values = HashMap::new();
        TraceContextPropagator::new().inject_context(context, &mut values);
        values.retain(|_, value| !value.is_empty());
        Self(values)
    }

    fn inherited() -> Self {
        Self(
            [
                (TRACEPARENT_HEADER, TRACEPARENT),
                (TRACESTATE_HEADER, TRACESTATE),
            ]
            .into_iter()
            .filter_map(|(header, variable)| Some((header.to_owned(), inherited(variable)?)))
            .collect(),
        )
    }

    fn add_headers(mut self, headers: &mut HeaderMap) {
        for header in [TRACEPARENT_HEADER, TRACESTATE_HEADER] {
            let Some(value) = self.0.remove(header).filter(|v| !v.is_empty()) else {
                continue;
            };
            // The propagator accepts an inherited tracestate that HTTP cannot carry.
            match HeaderValue::try_from(value) {
                Ok(value) => {
                    headers.insert(header, value);
                }
                Err(error) => tracing::debug!(header, %error, "trace header not sent"),
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn context(&self, current: &Context) -> Context {
        TraceContextPropagator::new().extract_with_context(current, &self.0)
    }

    /// Continues the trace this was taken from.
    pub async fn scope<T>(&self, future: impl Future<Output = T>) -> T {
        let context = self.context(&Context::current());
        future.with_context(context).await
    }
}

#[derive(Clone, Copy)]
pub struct Launch<'a> {
    pub epoch: &'a str,
    pub id: Option<&'a str>,
    pub card: Option<&'a str>,
    pub card_kind: Option<CardKind>,
    pub lane: &'a str,
    pub account: Option<&'a str>,
}

// A child is a work card in its own right. Peel generated ~gate~round
// suffixes from the right. A gate can judge a bug, and a bug can be on a
// gate. Two consecutive gates would instead consume part of the work ID.
fn work_card(mut card: &str, kind: Option<CardKind>) -> &str {
    if kind == Some(CardKind::Work) {
        return card;
    }
    let mut gate = false;
    while let Some((prefix, round)) = card.rsplit_once('~')
        && !round.is_empty()
        && round.bytes().all(|b| b.is_ascii_digit())
        && let Some((subject, name)) = prefix.rsplit_once('~')
        && !subject.is_empty()
        && !name.is_empty()
    {
        let bug = name.eq_ignore_ascii_case("bug");
        if gate && !bug {
            break;
        }
        gate = !bug;
        card = subject;
    }
    card
}

impl<'a> Launch<'a> {
    fn fields(self) -> impl Iterator<Item = (&'static str, &'a str)> {
        [
            (EPOCH, Some(self.epoch)),
            (LAUNCH_ID, self.id),
            (
                WORK_CARD,
                self.card.map(|name| work_card(name, self.card_kind)),
            ),
            (CARD, self.card),
            (LANE, Some(self.lane)),
            (ACCOUNT_KEY, self.account),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
    }

    /// Configured harnesses can be wrappers. For an explicit command without an account,
    /// recognize only the harness executable itself.
    pub fn claude(self, executable: Option<&str>) -> bool {
        self.account
            .or(executable)
            .is_some_and(|name| name == "claude" || name.starts_with("claude:"))
    }

    fn resource_attributes(self) -> String {
        const ESCAPE: &percent_encoding::AsciiSet =
            &CONTROLS.add(b' ').add(b',').add(b'=').add(b'%');
        let inherited = inherited(RESOURCE_ATTRIBUTES).unwrap_or_default();
        let provided = inherited.split(',').filter(|field| {
            field
                .split_once('=')
                .is_some_and(|(key, _)| !reserved(key.trim()))
        });
        provided
            .map(str::to_owned)
            .chain(
                self.fields()
                    .map(|(key, value)| format!("{key}={}", utf8_percent_encode(value, ESCAPE))),
            )
            .collect::<Vec<_>>()
            .join(",")
    }
}

pub fn account() -> Option<String> {
    inherited(ACCOUNT)
}

// A hand report runs in a new process. The receipt names the piece but
// omits its kind, so a work ID can look like a generated gate.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum SavedLaunch {
    Claim { launch: Id, card_kind: CardKind },
    Legacy(Id),
}

fn launch_path(epoch: &Id, lane: &Id, claim: &str) -> Result<std::path::PathBuf, Error> {
    let service = crate::api::base()?;
    let key = crate::git::sha256(
        format!("{service}\0{}\0{claim}", lane.as_str().to_ascii_lowercase()).as_bytes(),
    );
    Ok(setup::state_dir(epoch)?.join("trace-launches").join(key))
}

pub fn remember(epoch: &Id, lane: &Id, claim: &str, launch: &Id, card_kind: CardKind) {
    if !enabled() {
        return;
    }
    let saved = launch_path(epoch, lane, claim).and_then(|path| {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        setup::write(
            &path,
            &SavedLaunch::Claim {
                launch: launch.clone(),
                card_kind,
            },
        )
    });
    if let Err(error) = saved {
        eprintln!("cm: could not save the trace launch: {error}");
    }
}

pub fn recover(epoch: &Id, lane: &Id, claim: &str) -> Option<(Id, Option<CardKind>)> {
    Context::current().get::<Tracing>()?;
    match launch_path(epoch, lane, claim).and_then(|path| setup::read(&path)) {
        Ok(record) => record.map(|(_, saved)| match saved {
            SavedLaunch::Claim { launch, card_kind } => (launch, Some(card_kind)),
            SavedLaunch::Legacy(launch) => (launch, None),
        }),
        Err(error) => {
            eprintln!("cm: could not recover the trace launch: {error}");
            None
        }
    }
}

fn reserved(key: &str) -> bool {
    matches!(
        key,
        EPOCH
            | WORK_CARD
            | LAUNCH_ID
            | CARD
            | REQUESTED_CARD
            | LANE
            | ACCOUNT_KEY
            | "service.name"
            | "service.version"
    )
}

// A launch can request a parent and receive a different piece. Carry the
// start interval into the claiming process and emit only after attribution.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Start {
    began: SystemTime,
    ended: SystemTime,
    #[serde(default, skip_serializing_if = "Carrier::is_empty")]
    trace: Carrier,
}

impl Start {
    pub fn finished(start: &Reserved) -> Self {
        Self {
            began: start.began,
            ended: SystemTime::now(),
            trace: start.carrier(),
        }
    }

    fn reserved(&self) -> Reserved {
        let mut reserved = Reserved::new();
        reserved.began = self.began;
        if let Some(ids) = &mut reserved.ids {
            let context = self.trace.context(&Context::new());
            if context.has_active_span() {
                ids.own = context.span().span_context().clone();
            }
        }
        reserved
    }

    pub fn attach(self) -> opentelemetry::ContextGuard {
        Context::current().with_value(self).attach()
    }

    pub fn inherited() -> Option<Self> {
        match serde_json::from_str(&inherited(START)?) {
            Ok(start) => Some(start),
            Err(error) => {
                eprintln!("cm: invalid trace start interval: {error}");
                None
            }
        }
    }
}

/// A span's identity and start time, chosen before its requests are sent. Often
/// only the reply names the card, without which the span is never exported.
pub struct Reserved {
    began: SystemTime,
    ids: Option<Ids>,
}

struct Ids {
    parent: Context,
    own: SpanContext,
}

impl Reserved {
    pub fn new() -> Self {
        let current = Context::current();
        Self {
            began: SystemTime::now(),
            ids: current.get::<Tracing>().map(|tracing| {
                let parent = tracing.parent(&current, None);
                let own = tracing.reserve(&parent);
                Ids { parent, own }
            }),
        }
    }

    fn context(&self) -> Option<Context> {
        self.ids
            .as_ref()
            .map(|ids| ids.parent.with_remote_span_context(ids.own.clone()))
    }

    pub fn carrier(&self) -> Carrier {
        self.context()
            .map_or_else(Carrier::default, |context| Carrier::new(&context))
    }

    pub async fn scope<T>(&self, future: impl Future<Output = T>) -> T {
        match self.context() {
            Some(context) => future.with_context(context).await,
            None => future.await,
        }
    }

    pub fn span(&self, name: &'static str, launch: Launch<'_>) -> Span {
        let span = self.ids.as_ref().and_then(|Ids { parent, own }| {
            let tracing = parent.get::<Tracing>()?;
            launch.id?;
            launch.card?;
            NEXT.set(Some((own.trace_id(), own.span_id())));
            let span = tracing.started(name, launch, self.began, parent);
            NEXT.set(None);
            Some(span)
        });
        Span(span)
    }
}

/// A launch's claim, and its start if this process reports it. From here on,
/// whatever this process does outside another span belongs to the launch.
pub struct Claim {
    start: Option<(Start, Reserved)>,
    span: Reserved,
}

impl Claim {
    pub fn new(start: Option<Start>) -> Self {
        let root = |span: &Reserved| {
            if let Some(Ids { parent, own }) = &span.ids
                && let Some(tracing) = parent.get::<Tracing>()
            {
                tracing.root.get_or_init(|| own.clone());
            }
        };
        let start = start.map(|start| {
            let span = start.reserved();
            root(&span);
            (start, span)
        });
        let span = Reserved::new();
        root(&span);
        Self { start, span }
    }

    pub async fn scope<T>(&self, future: impl Future<Output = T>) -> T {
        self.span.scope(future).await
    }

    /// Exports the start and claim once a reply names the card.
    pub fn answered(
        &self,
        launch: Launch<'_>,
        requested: Option<&str>,
        reply: &Result<ClaimReply, Error>,
    ) {
        let (card, card_kind) = match reply {
            Ok(ClaimReply::Claimed(claim)) => (&claim.card, Some(claim.card_kind)),
            Err(Error::Refused(Problem::ClaimClosed(closed))) => (&closed.card, None),
            _ => return,
        };
        let launch = Launch {
            card: Some(card),
            card_kind,
            ..launch
        };
        let span = |reserved: &Reserved, name| {
            let span = reserved.span(name, launch);
            if let Some(card) = requested {
                span.text(REQUESTED_CARD, card);
            }
            span
        };
        if let Some((start, reserved)) = &self.start {
            span(reserved, "cm.start").end_at(start.ended);
        }
        let claim = span(&self.span, "cm.claim");
        if reply.is_ok() {
            claim.outcome("claimed");
        } else {
            claim.failed(Failure::ClaimClosed);
        }
    }
}

// Only these categories cross the exporter boundary. In particular, a
// result parser's diagnostic can contain the worker's response.
pub enum Failure {
    ClaimClosed,
    CancellationCheck,
    Harness,
    ProviderRefused,
    LeaseCutoff,
    WorkerFailed,
    MissingResult,
    InvalidResult,
    Blocked,
    Preparation,
    Report,
    Tool,
}

pub struct Span(Option<Context>);

impl Span {
    pub fn new(name: &'static str, launch: Launch<'_>) -> Self {
        Reserved::new().span(name, launch)
    }

    pub fn api(method: &http::Method, route: &'static str, headers: &mut HeaderMap) -> Self {
        let current = Context::current();
        let Some(tracing) = current.get::<Tracing>() else {
            return Self(None);
        };
        let parent = tracing.parent(&current, current.get());
        let span = tracing.tracer.start_with_context("cm.api", &parent);
        let context = parent.with_span(span);
        Carrier::new(&context).add_headers(headers);
        let span = Self(Some(context));
        span.text("http.request.method", method.as_str());
        span.text("http.route", route);
        span
    }

    pub fn api_status(&self, status: http::StatusCode) {
        self.count("http.response.status_code", status.as_u16().into());
        if status.as_u16() >= 400
            && let Some(context) = &self.0
        {
            context.span().set_status(Status::error(""));
        }
    }

    pub fn api_error(&self, reason: &'static str) {
        self.text("error.type", reason);
        if let Some(context) = &self.0 {
            context.span().set_status(Status::error(reason));
        }
    }

    /// Whether this span goes anywhere.
    pub fn on(&self) -> bool {
        self.0.is_some()
    }

    /// A span under this one, for a caller outside its scope.
    pub fn child(&self, name: &'static str, launch: Launch<'_>, began: SystemTime) -> Self {
        Self(self.0.as_ref().and_then(|parent| {
            let tracing = parent.get::<Tracing>()?;
            Some(tracing.started(name, launch, began, parent))
        }))
    }

    pub fn text(&self, key: &'static str, value: &str) {
        if let Some(context) = &self.0 {
            context
                .span()
                .set_attribute(KeyValue::new(key, value.to_owned()));
        }
    }

    pub fn failed(&self, failure: Failure) {
        let category = match failure {
            Failure::ClaimClosed => "claim_closed",
            Failure::CancellationCheck => "cancellation_check",
            Failure::Harness => "harness_error",
            Failure::ProviderRefused => "provider_refused",
            Failure::LeaseCutoff => "lease_cutoff",
            Failure::WorkerFailed => "worker_failed",
            Failure::MissingResult => "missing_result",
            Failure::InvalidResult => "invalid_result",
            Failure::Blocked => "blocked",
            Failure::Preparation => "preparation_failed",
            Failure::Report => "report_failed",
            Failure::Tool => "tool_failed",
        };
        if let Some(context) = &self.0 {
            self.outcome(category);
            context
                .span()
                .set_attribute(KeyValue::new("error.type", category));
            context.span().set_status(Status::error(category));
        }
    }

    pub fn outcome(&self, outcome: &'static str) {
        self.text("cm.outcome", outcome);
    }

    pub fn end_at(mut self, time: SystemTime) {
        if let Some(context) = self.0.take() {
            context.span().end_with_timestamp(time);
        }
    }

    pub fn revision(&self, revision: &RevisionBody) {
        match revision {
            RevisionBody::PullBody(pull) => {
                self.text("cm.pull", &pull.pull);
                self.text("cm.commit", &pull.head);
            }
            RevisionBody::CommitBody(commit) => self.text("cm.commit", &commit.commit),
        }
    }

    pub fn verdict(&self, verdict: VerdictWord) {
        self.text("cm.verdict", &verdict.to_string());
    }

    pub fn cost(&self, cost: f64) {
        self.number("cm.cost_usd", cost);
    }

    fn number(&self, key: impl Into<Key>, value: f64) {
        if let Some(context) = &self.0 {
            context.span().set_attribute(KeyValue::new(key, value));
        }
    }

    pub fn usage(&self, usage: &Usage, cache_write: u64) {
        self.input(usage, cache_write);
        self.count("gen_ai.usage.output_tokens", usage.output_tokens);
    }

    /// What went in, for a reply whose output is not known.
    pub fn input(&self, usage: &Usage, cache_write: u64) {
        for (key, count) in [
            ("gen_ai.usage.input_tokens", usage.input_tokens),
            (
                "gen_ai.usage.cache_read.input_tokens",
                usage.cached_input_tokens,
            ),
            ("gen_ai.usage.cache_creation.input_tokens", cache_write),
        ] {
            self.count(key, count);
        }
    }

    pub fn count(&self, key: impl Into<Key>, count: u64) {
        if let Some(context) = &self.0
            && let Ok(count) = i64::try_from(count)
        {
            context.span().set_attribute(KeyValue::new(key, count));
        }
    }

    pub async fn in_scope<T>(&self, future: impl Future<Output = T>) -> T {
        match &self.0 {
            Some(context) => future.with_context(context.clone()).await,
            None => future.await,
        }
    }

    pub fn harness_child(
        &self,
        command: &mut Spec,
        executable: Option<&str>,
        args: &[String],
        launch: Launch<'_>,
        private: bool,
    ) -> Option<relay::Relay> {
        if !strip_exporters(command) && !private {
            command.args(args);
            return None;
        }
        disable_content_logging(command);
        // Removing the exporter setting must not re-enable forwarding in a nested cm.
        if private || Context::current().get::<TracesDisabled>().is_some() {
            command.env_remove(TRACEPARENT).env_remove(TRACESTATE);
        }
        if private {
            command
                .env("OTEL_SDK_DISABLED", "true")
                .env("CLAUDE_CODE_ENABLE_TELEMETRY", "0")
                .env("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA", "0");
        }
        let codex = launch.account.or(executable) == Some("codex");
        let claude = launch.claude(executable);
        // Codex accepts options even after the stdin prompt (`-`). Read and
        // override the same options, leaving everything after `--` untouched.
        let (options, prompt) = args.split_at(
            args.iter()
                .position(|arg| arg == "--")
                .unwrap_or(args.len()),
        );
        let mut relay = None;
        if !private
            && let Some(context) = &self.0
            && let Some(tracing) = context.get::<Tracing>()
            && (codex || claude)
        {
            inject(context, command);
            let attributes = launch.resource_attributes();
            command.env(RESOURCE_ATTRIBUTES, &attributes);
            let (input, worker) = if codex {
                let worker = relay::Worker::codex(&attributes, context.span().span_context());
                (relay::codex_input(options), worker)
            } else {
                (relay::Input::Http, relay::Worker::claude(&attributes))
            };
            match relay::Relay::start(tracing, input, worker) {
                Ok(listener) => relay = Some(listener),
                Err(error) => eprintln!("cm: agent traces disabled: {error}"),
            }
        }
        if claude {
            if let Some(listener) = &relay {
                // Let managed Claude settings override the common endpoint. A
                // trace-specific endpoint here would shadow a managed common one.
                command
                    .env("OTEL_EXPORTER_OTLP_ENDPOINT", listener.origin())
                    .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
                    .env("OTEL_TRACES_EXPORTER", "otlp")
                    .env("CLAUDE_CODE_ENABLE_TELEMETRY", "1")
                    .env("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA", "1");
            } else {
                command.env("OTEL_TRACES_EXPORTER", "none");
            }
        }
        if !codex {
            command.args(args);
            return relay;
        }
        command.args(options);
        if let Some(listener) = &relay {
            command.args(["-c", &listener.codex_exporter()]);
            let attributes = toml::Value::Table(toml::Table::from_iter(
                launch
                    .fields()
                    .map(|(key, value)| (key.into(), value.into())),
            ));
            command.args(["-c", &format!("otel.span_attributes={attributes}")]);
        } else {
            command.args(["-c", "otel.trace_exporter=\"none\""]);
        }
        // Codex rejects an empty helper command. Supply an empty header map
        // without running the configured helper, even when tracing is off.
        command.args([
            "-c",
            "otel.headers_helper=\"echo {}\"",
            "-c",
            "otel.headers_helper_refresh_interval_ms=60000",
            "-c",
            "otel.exporter=\"none\"",
            "-c",
            "otel.metrics_exporter=\"none\"",
            "-c",
            "otel.log_user_prompt=false",
        ]);
        command.args(prompt);
        relay
    }
}

/// Remove the parent's export destinations and credentials even when its
/// telemetry failed to start. Return whether a harness needs overrides.
fn strip_exporters(command: &mut Spec) -> bool {
    command
        .env_remove(ACCOUNT)
        .env_remove(START)
        .env_remove(SETTINGS_ENDPOINT)
        .env_remove(SETTINGS_HEADERS)
        .env_remove(exports::RESULTS);
    // Strip all runner exporter settings even if tracing failed to start.
    let mut configured = enabled() || env::var_os(SETTINGS_ENDPOINT).is_some();
    for (key, _) in env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"OTEL_") {
            configured = true;
            if key.as_encoded_bytes().starts_with(b"OTEL_EXPORTER_") {
                command.env_remove(key);
            }
        }
    }
    configured
}

pub(crate) fn disable_content_logging(command: &mut Spec) {
    command.env_remove("OTEL_TRACES_EXPORTER");
    command
        .env("OTEL_LOGS_EXPORTER", "none")
        .env("OTEL_METRICS_EXPORTER", "none")
        .env("OTEL_LOG_USER_PROMPTS", "0")
        .env("OTEL_LOG_ASSISTANT_RESPONSES", "0")
        .env("OTEL_LOG_TOOL_DETAILS", "0")
        .env("OTEL_LOG_TOOL_CONTENT", "0")
        .env("OTEL_LOG_RAW_API_BODIES", "0")
        .env("ENABLE_BETA_TRACING_DETAILED", "0");
}

pub fn runner_child(command: &mut Spec, account: Option<&str>, launch: &Id, log: &Path) {
    let context = Context::current();
    if let Some(tracing) = context.get::<Tracing>() {
        exports::hand_over(&tracing.reader, command, launch, log);
    }
    if context.get::<TracesDisabled>().is_some() {
        command.env("OTEL_TRACES_EXPORTER", "none");
    } else if let Some(tracing) = context.get::<Tracing>()
        && let Source::Settings { headers_file, .. } = &tracing.target.source
    {
        command.env(SETTINGS_ENDPOINT, tracing.target.endpoint.to_string());
        match headers_file {
            Some(file) => command.env(SETTINGS_HEADERS, file),
            None => command.env_remove(SETTINGS_HEADERS),
        };
    }
    if context.get::<Tracing>().is_some()
        && let Some(start) = context.get::<Start>()
    {
        match serde_json::to_string(start) {
            Ok(interval) => {
                command.env(START, interval);
            }
            Err(error) => eprintln!("cm: cannot pass trace start interval: {error}"),
        }
    }
    // cm work also needs the account to isolate the harness without a span.
    if let Some(account) = account {
        command.env(ACCOUNT, account);
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(context) = &self.0 {
            context.span().end();
        }
    }
}

fn inject(context: &Context, command: &mut Spec) {
    let carrier = Carrier::new(context);
    for (header, variable) in [
        (TRACEPARENT_HEADER, TRACEPARENT),
        (TRACESTATE_HEADER, TRACESTATE),
    ] {
        if let Some(value) = carrier.0.get(header) {
            command.env(variable, value);
        } else {
            command.env_remove(variable);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{HeadersProblem, Settings, read_headers};

    fn file(dir: &tempfile::TempDir, text: &str, mode: u32) -> std::path::PathBuf {
        let path = dir.path().join("headers");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn a_headers_file_gives_each_line_as_a_sensitive_header() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o600, 0o400] {
            let path = file(
                &dir,
                "Authorization=Basic a2V5Og==\nX-Stream=old\n\n x-stream = cm \n",
                mode,
            );
            let headers = read_headers(&path).unwrap();
            assert_eq!(headers["authorization"], "Basic a2V5Og==");
            assert!(headers["authorization"].is_sensitive());
            assert_eq!(headers["x-stream"], "cm");
            assert_eq!(headers.len(), 2);
        }
    }

    #[test]
    fn a_headers_file_with_a_bad_line_refuses_the_settings_naming_each_line_not_its_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(
            &dir,
            "Authorization=Basic secret-one\nsecret-two\nbad name=secret-three\nx=secret\u{7}four\n",
            0o600,
        );
        let problems = read_headers(&path).unwrap_err();
        assert!(matches!(
            problems[..],
            [
                HeadersProblem::NoEquals(2),
                HeadersProblem::Name(3),
                HeadersProblem::Value(4)
            ]
        ));
        let error = Settings {
            traces_endpoint: "https://collector.invalid/v1/traces".to_owned(),
            headers_file: Some(path.clone()),
        }
        .load(dir.path())
        .err()
        .unwrap()
        .to_string();
        assert_eq!(
            error,
            format!(
                "[telemetry] headers_file {}: line 2: not Name=value, line 3: not a header name, \
                 line 4: not a header value",
                path.display()
            )
        );
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn a_headers_file_wider_than_0600_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for mode in [0o644, 0o640, 0o700, 0o604] {
            let path = file(&dir, "Authorization=Basic secret\n", mode);
            let problems = read_headers(&path).unwrap_err();
            assert!(
                matches!(problems[..], [HeadersProblem::Mode(found)] if found == mode),
                "{mode:o}: {problems:?}"
            );
            assert_eq!(
                problems[0].to_string(),
                format!("mode {mode:04o} is wider than 0600")
            );
        }
    }

    #[test]
    fn a_relative_headers_file_starts_at_the_settings_folder() {
        let dir = tempfile::tempdir().unwrap();
        file(&dir, "x=y\n", 0o600);
        let configured = Settings {
            traces_endpoint: "http://collector.invalid".to_owned(),
            headers_file: Some("headers".into()),
        }
        .load(dir.path())
        .unwrap();
        let (path, headers) = configured.headers.unwrap();
        assert_eq!(path, dir.path().join("headers"));
        assert_eq!(headers["x"], "y");
    }
}
