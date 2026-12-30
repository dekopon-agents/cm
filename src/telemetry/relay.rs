//! A launch owns one loopback listener. Decode only OTLP traces and build
//! fresh requests in both directions. Neither peer gets the other's headers.

mod codex;

use std::convert::Infallible;
use std::env;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use opentelemetry::KeyValue;
use opentelemetry::trace::SpanContext;
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest as Batch, ExportTraceServiceResponse as Ack,
    trace_service_client::TraceServiceClient,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans};
use opentelemetry_proto::transform::common::tonic::{Attributes, ResourceAttributesWithSchema};
use opentelemetry_proto::transform::trace::tonic::group_spans_by_resource_and_scope;
use opentelemetry_sdk::error::{OTelSdkError, OTelSdkResult};
use opentelemetry_sdk::trace::{SpanData, SpanExporter};
use percent_encoding::percent_decode_str;
use prost::Message;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tonic::transport::{Channel, ClientTlsConfig};

use super::{ConfigError, Source, Target, Tracing, Transport, http_client, setting, timeout};

const PATH: &str = "/v1/traces";
const GRPC_PATH: &str = "/opentelemetry.proto.collector.trace.v1.TraceService/Export";
const JSON: &str = "application/json";
const PROTO: &str = "application/x-protobuf";
const MAX_BATCH: usize = 4 * 1024 * 1024; // Same bound as tonic's unary decoder.

#[derive(Clone, Copy)]
pub(super) enum Input {
    Http,
    Grpc,
}

// Codex deep-merges the CLI layer into the file, including the keys of
// externally tagged enums. Adding otlp-http beside otlp-grpc fails startup.
// Only the variant is needed. Never copy settings or print TOML diagnostics
// (they can include the offending line).
pub(super) fn codex_input(args: &[String]) -> Input {
    if args.iter().any(|arg| arg == "--ignore-user-config") {
        return Input::Http;
    }
    let Some(home) = crate::harness::codex::user_home() else {
        return Input::Http;
    };
    let profile = args
        .iter()
        .enumerate()
        .find_map(|(i, arg)| match arg.as_str() {
            "-p" | "--profile" => args.get(i + 1).map(String::as_str),
            _ => arg
                .strip_prefix("--profile=")
                .or_else(|| arg.strip_prefix("-p="))
                .or_else(|| arg.strip_prefix("-p")),
        });
    let mut input = Input::Http;
    for path in std::iter::once(home.join("config.toml")).chain(
        profile
            .filter(|name| !name.contains('/'))
            .map(|name| home.join(format!("{name}.config.toml"))),
    ) {
        let contents = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                eprintln!("cm: cannot check Codex exporter type: {error}");
                continue;
            }
        };
        match toml::from_str::<toml::Table>(&contents) {
            Ok(config) => {
                if let Some(exporter) = config
                    .get("otel")
                    .and_then(|otel| otel.get("trace_exporter"))
                {
                    input = if exporter.get("otlp-grpc").is_some() {
                        Input::Grpc
                    } else {
                        Input::Http
                    };
                }
            }
            Err(error) => eprintln!("cm: invalid Codex TOML at bytes {:?}", error.span()),
        }
    }
    input
}

pub(super) struct Worker {
    labels: Resource,
    filter: Option<codex::Filter>,
}

impl Worker {
    pub(super) fn codex(attributes: &str, worker: &SpanContext) -> Self {
        Self {
            labels: runner_resource(attributes, "cm-worker-codex"),
            filter: Some(codex::Filter::new(worker)),
        }
    }

    pub(super) fn claude(attributes: &str) -> Self {
        Self {
            labels: runner_resource(attributes, "cm-worker-claude"),
            filter: None,
        }
    }
}

pub(crate) struct Relay {
    addr: SocketAddr,
    input: Input,
    task: JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Relay {
    pub(super) fn start(
        tracing: &Tracing,
        input: Input,
        worker: Worker,
    ) -> Result<Self, ConfigError> {
        // The harness blocks the command runtime in wait(). Serve on the
        // export runtime, whose reactor is alive throughout the launch.
        let _guard = tracing.runtime.enter();
        let collector = Arc::new(Collector::new(&tracing.target, worker)?);
        let socket =
            std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(ConfigError::Listener)?;
        socket
            .set_nonblocking(true)
            .map_err(ConfigError::Listener)?;
        let addr = socket.local_addr().map_err(ConfigError::Listener)?;
        let listener = TcpListener::from_std(socket).map_err(ConfigError::Listener)?;
        let task = tracing.runtime.spawn(serve(listener, collector, input));
        Ok(Self { addr, input, task })
    }

    pub(super) fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub(super) fn codex_exporter(&self) -> String {
        let origin = self.origin();
        match self.input {
            Input::Grpc => format!(r#"otel.trace_exporter={{otlp-grpc={{endpoint="{origin}"}}}}"#),
            Input::Http => format!(
                r#"otel.trace_exporter={{otlp-http={{endpoint="{origin}{PATH}",protocol="json"}}}}"#
            ),
        }
    }
}

async fn serve(listener: TcpListener, collector: Arc<Collector>, input: Input) {
    // Dropping the accept loop also cancels open connections, including
    // incomplete requests left behind by a killed worker.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = result {
                    eprintln!("cm: trace relay connection task: {error}");
                }
            }
            accepted = listener.accept(), if connections.len() < 8 => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        eprintln!("cm: trace relay accept: {error}");
                        break;
                    }
                };
                connections.spawn(connection(stream, collector.clone(), input));
            }
        }
    }
}

async fn connection(stream: TcpStream, collector: Arc<Collector>, input: Input) {
    let io = TokioIo::new(stream);
    let result = match input {
        Input::Grpc => {
            http2::Builder::new(TokioExecutor::new())
                .max_concurrent_streams(8)
                .serve_connection(
                    io,
                    service_fn(move |req| grpc_export(collector.clone(), req)),
                )
                .await
        }
        Input::Http => {
            http1::Builder::new()
                // Tell the exporter to reconnect between batches. Otherwise
                // the next header timeout also fires on an idle connection.
                .keep_alive(false)
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .serve_connection(
                    io,
                    service_fn(move |req| http_export(collector.clone(), req)),
                )
                .await
        }
    };
    if let Err(error) = result {
        eprintln!("cm: trace relay connection: {error}");
    }
}

async fn grpc_export(
    collector: Arc<Collector>,
    req: Request<Incoming>,
) -> Result<Response<tonic::body::Body>, Infallible> {
    if req.method() != Method::POST || req.uri().path() != GRPC_PATH || req.uri().query().is_some()
    {
        return Ok(tonic::Status::unimplemented("traces only").into_http());
    }
    let service = tower::service_fn(move |request: tonic::Request<Batch>| {
        let collector = collector.clone();
        async move {
            match collector.export(request.into_inner()).await {
                StatusCode::OK => Ok(tonic::Response::new(Ack::default())),
                StatusCode::BAD_REQUEST => Err(tonic::Status::invalid_argument("invalid traces")),
                _ => Err(tonic::Status::unavailable("trace export failed")),
            }
        }
    });
    Ok(tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
        .unary(service, req)
        .await)
}

async fn http_export(
    collector: Arc<Collector>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let mut response = Response::new(Full::default());
    let status = receive(&collector, req).await;
    *response.status_mut() = status;
    if status == StatusCode::OK {
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(JSON));
        *response.body_mut() = Full::from("{}");
    }
    Ok(response)
}

async fn receive(collector: &Collector, req: Request<Incoming>) -> StatusCode {
    if req.method() != Method::POST || req.uri() != PATH {
        return StatusCode::NOT_FOUND;
    }
    // Codex can retain a configured protobuf Content-Type even when the
    // launch selects JSON. Validate the bounded trace body independently.
    let read = Limited::new(req.into_body(), MAX_BATCH).collect();
    let body = match tokio::time::timeout(Duration::from_secs(10), read).await {
        Err(error) => {
            eprintln!("cm: trace relay body timeout: {error}");
            return StatusCode::REQUEST_TIMEOUT;
        }
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(error)) => {
            eprintln!("cm: trace relay request body: {error}");
            return StatusCode::PAYLOAD_TOO_LARGE;
        }
    };
    match serde_json::from_slice(&body) {
        Ok(batch) => collector.export(batch).await,
        Err(error) => {
            eprintln!(
                "cm: invalid trace JSON at {}:{}",
                error.line(),
                error.column()
            );
            StatusCode::BAD_REQUEST
        }
    }
}

enum Destination {
    Http {
        client: reqwest::Client,
        endpoint: String,
        protocol: Protocol,
    },
    Grpc(TraceServiceClient<Channel>),
}

enum Protocol {
    Json,
    Protobuf,
}

// Worker batches have a replacement OTLP resource. cm's own spans arrive
// from the SDK with the resource used to group them into an OTLP batch.
struct Collector<R = Worker> {
    destination: Destination,
    headers: HeaderMap,
    resource: R,
}

pub(super) fn settings_exporter(
    target: &Target,
) -> Result<impl SpanExporter + 'static, ConfigError> {
    Collector::new(target, ResourceAttributesWithSchema::default())
}

impl std::fmt::Debug for Collector<ResourceAttributesWithSchema> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OTLP trace collector")
    }
}

impl SpanExporter for Collector<ResourceAttributesWithSchema> {
    fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
        self.resource = resource.into();
    }

    async fn export(&self, spans: Vec<SpanData>) -> OTelSdkResult {
        self.send(Batch {
            resource_spans: group_spans_by_resource_and_scope(spans, &self.resource),
        })
        .await
    }
}

impl<R> Collector<R> {
    fn new(target: &Target, resource: R) -> Result<Self, ConfigError> {
        let destination = match target.transport {
            Transport::Grpc => {
                let mut endpoint = Channel::builder(target.endpoint.clone()).timeout(timeout());
                if target.endpoint.scheme_str() == Some("https") {
                    endpoint = endpoint
                        .tls_config(ClientTlsConfig::new().with_enabled_roots())
                        .map_err(ConfigError::GrpcClient)?;
                }
                Destination::Grpc(TraceServiceClient::new(endpoint.connect_lazy()))
            }
            transport => Destination::Http {
                client: http_client()?,
                endpoint: target.endpoint.to_string(),
                protocol: if transport == Transport::HttpJson {
                    Protocol::Json
                } else {
                    Protocol::Protobuf
                },
            },
        };
        let headers = match &target.source {
            Source::Environment => runner_headers()?,
            Source::Settings { headers, .. } => headers.clone(),
        };
        Ok(Self {
            destination,
            headers,
            resource,
        })
    }

    async fn send(&self, batch: Batch) -> OTelSdkResult {
        match &self.destination {
            Destination::Http {
                client,
                endpoint,
                protocol,
            } => {
                let request = client.post(endpoint).headers(self.headers.clone());
                let request = match protocol {
                    Protocol::Json => request.json(&batch),
                    Protocol::Protobuf => request
                        .header(header::CONTENT_TYPE, PROTO)
                        .body(batch.encode_to_vec()),
                };
                match request.send().await {
                    Ok(response) if response.status().is_success() => Ok(()),
                    Ok(response) => {
                        Err(OTelSdkError::InternalFailure(response.status().to_string()))
                    }
                    Err(error) => Err(OTelSdkError::InternalFailure(
                        error.without_url().to_string(),
                    )),
                }
            }
            Destination::Grpc(client) => {
                let mut request = tonic::Request::new(batch);
                *request.metadata_mut() =
                    tonic::metadata::MetadataMap::from_headers(self.headers.clone());
                match client.clone().export(request).await {
                    Ok(_) => Ok(()),
                    Err(status) => Err(OTelSdkError::InternalFailure(status.code().to_string())),
                }
            }
        }
    }
}

impl Collector {
    fn validated(batch: Batch) -> Option<Vec<ScopeSpans>> {
        let scope_spans: Vec<_> = batch
            .resource_spans
            .into_iter()
            .flat_map(|r| r.scope_spans)
            .collect();
        // The protobuf decoder defaults missing fields, even for an empty
        // object in the spans array. Require OTLP trace and span identities.
        let mut spans = scope_spans.iter().flat_map(|scope| &scope.spans).peekable();
        if spans.peek().is_none()
            || spans.any(|span| {
                span.trace_id.len() != 16
                    || span.span_id.len() != 8
                    || span.trace_id == [0; 16]
                    || span.span_id == [0; 8]
            })
        {
            return None;
        }
        Some(scope_spans)
    }

    async fn export(&self, batch: Batch) -> StatusCode {
        let Some(mut scope_spans) = Self::validated(batch) else {
            return StatusCode::BAD_REQUEST;
        };
        if let Some(filter) = &self.resource.filter {
            filter.apply(&mut scope_spans).await;
            if scope_spans.is_empty() {
                return StatusCode::OK;
            }
        }
        let resource = &self.resource.labels;
        // Harnesses can omit or override labels, even within one batch.
        // Replace only reserved keys and leave all other span data intact.
        for span in scope_spans.iter_mut().flat_map(|scope| &mut scope.spans) {
            span.attributes.retain(|field| !super::reserved(&field.key));
            span.attributes.extend(
                resource
                    .attributes
                    .iter()
                    .filter(|field| super::reserved(&field.key) && field.key.starts_with("cm."))
                    .cloned(),
            );
        }
        let batch = Batch {
            resource_spans: vec![ResourceSpans {
                resource: Some(resource.clone()),
                scope_spans,
                ..ResourceSpans::default()
            }],
        };
        match self.send(batch).await {
            Ok(()) => StatusCode::OK,
            Err(error) => {
                eprintln!("cm: agent trace export: {error}");
                StatusCode::BAD_GATEWAY
            }
        }
    }
}

// Match the SDK's signal-specific precedence and percent-decoding. Report
// malformed entries individually without logging the configured strings.
fn runner_headers() -> Result<HeaderMap, ConfigError> {
    let mut headers = HeaderMap::new();
    const TRACES: &str = "OTEL_EXPORTER_OTLP_TRACES_HEADERS";
    let name = if env::var_os(TRACES).is_some() {
        TRACES
    } else {
        "OTEL_EXPORTER_OTLP_HEADERS"
    };
    if let Some(raw) = setting(name)? {
        for pair in raw.split_terminator(',') {
            let Some((name, value)) = pair.split_once('=') else {
                eprintln!("cm: missing '=' in OTLP header");
                continue;
            };
            match (
                HeaderName::from_bytes(name.trim().as_bytes()),
                HeaderValue::from_bytes(&percent_decode_str(value.trim()).collect::<Vec<_>>()),
            ) {
                (Ok(name), Ok(value)) => {
                    headers.insert(name, value);
                }
                (Err(error), _) => eprintln!("cm: OTLP header name: {error}"),
                (_, Err(error)) => eprintln!("cm: OTLP header value: {error}"),
            }
        }
    }
    Ok(headers)
}

fn runner_resource(attributes: &str, service: &'static str) -> Resource {
    // Reconstruct from the runner's copy, never by filtering on keys
    // supplied by the worker (even a launch label can be overwritten).
    let fields = attributes.split(',').filter_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        Some(KeyValue::new(
            key.trim().to_owned(),
            percent_decode_str(value.trim())
                .decode_utf8_lossy()
                .into_owned(),
        ))
    });
    Resource {
        attributes: Attributes::from(fields.chain([
            KeyValue::new("service.name", service),
            KeyValue::new("service.version", crate::CLI_VERSION),
        ]))
        .0,
        ..Resource::default()
    }
}
