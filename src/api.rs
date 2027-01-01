//! The client generated from `openapi/cm-api.json`, and the one way every command calls
//! it: with `cm-version` on every request, a token read from its file for that call
//! only, and any answer outside the document turned into an error that names it. With
//! tracing on, each request also carries the trace it belongs to.

use std::future::Future;
use std::ops::Range;
use std::time::{Duration, Instant};

use progenitor_client::{ClientHooks, ClientInfo, Error as Sent, OperationInfo, ResponseValue};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::redirect;
use serde::Serialize;

use crate::error::Error;
use crate::telemetry;
use crate::tokens::Token;

#[allow(
    clippy::all,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    dead_code,
    unused_imports
)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/api.rs"));
}

pub use generated::{Client, types};

include!(concat!(env!("OUT_DIR"), "/routes.rs"));

/// The document the client was generated from.
pub const DOCUMENT: &str = include_str!(concat!(env!("OUT_DIR"), "/cm-api.json"));

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a call that gets no answer is sent again: thirty minutes, after which a report is
/// kept as unsent. Only a debug build, which the tests run, reads `CM_PATIENCE_SECONDS`, so a
/// test reaches the end of it; a release build has no such setting.
pub fn patience() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(seconds) = std::env::var("CM_PATIENCE_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_secs(seconds);
    }
    Duration::from_secs(30 * 60)
}

tokio::task_local! {
    /// The body of the answer to the call [`call`] is making, kept by `exec`: the generated
    /// client decodes it with serde alone, which reads more than one form into a type, so
    /// `call` requires what was decoded to write back as this body.
    static BODY: std::cell::RefCell<Vec<u8>>;
}

/// Every answer's body is kept for [`call`]. A 5xx is the API failing, whatever its body:
/// one that holds no `Problem`, as a gateway's empty or HTML page, is turned into the status
/// error it is, so the call is sent again like any 5xx and never read as an answer outside
/// the document.
impl ClientHooks for Client {
    async fn exec(
        &self,
        request: reqwest::Request,
        info: &OperationInfo,
    ) -> reqwest::Result<reqwest::Response> {
        let kept = send(self.client(), request, route(info.operation_id)).await?;
        let _ = BODY.try_with(|body| body.replace(kept.body().clone()));
        let problem = crate::strict::from_slice::<types::Problem>(kept.body()).is_ok();
        let status = kept.status();
        let kept = reqwest::Response::from(kept);
        match problem || !status.is_server_error() {
            true => Ok(kept),
            false => kept.error_for_status(),
        }
    }
}

/// A deadline or stop can drop either await without a reqwest error. Keep
/// the failure for the unfinished operation until the entire body arrives.
struct Attempt {
    span: telemetry::Span,
    outcome: Outcome,
}

enum Outcome {
    /// Dropping an idle read is the normal end of a quiet interval.
    Waiting,
    Request,
    Connect,
    Timeout,
    ReadBody,
    Complete,
}

impl Outcome {
    fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Request => Some("request"),
            Self::Connect => Some("connect"),
            Self::Timeout => Some("timeout"),
            Self::ReadBody => Some("read response body"),
            Self::Waiting | Self::Complete => None,
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if let Some(reason) = self.outcome.reason() {
            self.span.api_error(reason);
        }
    }
}

/// One attempt, including the body read. Only a document pattern or a fixed
/// raw route may identify it outside the client.
async fn send(
    client: &reqwest::Client,
    mut request: reqwest::Request,
    route: &'static str,
) -> reqwest::Result<http::Response<Vec<u8>>> {
    let method = request.method().clone();
    let waiting = route == self::route("wait_for_events");
    let mut attempt = Attempt {
        span: telemetry::Span::api(&method, route, request.headers_mut()),
        outcome: if waiting {
            Outcome::Waiting
        } else {
            Outcome::Request
        },
    };
    let began = Instant::now();
    let mut answer = client.execute(request).await.inspect_err(|error| {
        if error.is_timeout() {
            attempt.outcome = Outcome::Timeout;
        } else if error.is_connect() {
            attempt.outcome = Outcome::Connect;
        } else {
            attempt.outcome = Outcome::Request;
        }
        tracing::debug!(%method, route, status = "no response", reason = attempt.outcome.reason(),
            duration_ms = began.elapsed().as_millis(), "API call");
    })?;
    let status = answer.status();
    attempt.span.api_status(status);
    let headers = std::mem::take(answer.headers_mut());
    if !waiting {
        attempt.outcome = Outcome::ReadBody;
    }
    let body = answer.bytes().await;
    attempt.outcome = if body.is_ok() {
        Outcome::Complete
    } else {
        Outcome::ReadBody
    };
    tracing::debug!(%method, route, status = status.as_u16(), reason = attempt.outcome.reason(),
        duration_ms = began.elapsed().as_millis(), "API call");
    let body = body?;
    attempt
        .span
        .count("http.response.body.size", body.len() as u64);
    let mut kept = http::Response::new(body.to_vec());
    *kept.status_mut() = status;
    *kept.headers_mut() = headers;
    Ok(kept)
}

/// Where the API's address was read.
#[derive(Debug, Clone, Copy)]
pub enum AddressSource {
    Environment,
    Config,
}

type NotAUrl = <reqwest::Url as std::str::FromStr>::Err;

/// Why a token is not sent to an address.
#[derive(Debug)]
pub enum AddressProblem {
    NoScheme,
    /// It has a scheme, and what follows is not a host and path.
    Unreadable {
        scheme: String,
        why: NotAUrl,
    },
    /// The scheme is not `https`, nor `http` to a loopback IP address.
    Scheme(String),
}

/// How what is sent to an address stays private.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Private {
    Https,
    /// `http` to a loopback IP address: only while it goes there itself, not through a proxy.
    Loopback,
}

/// The API's address: `CM_API`, else `api` in the user's cm config. An address that would
/// carry a token in the clear is an error.
pub fn base() -> Result<String, Error> {
    address().map(|(base, _)| base)
}

fn address() -> Result<(String, Private), Error> {
    let (base, source) = match std::env::var("CM_API") {
        Ok(base) => (base, AddressSource::Environment),
        Err(std::env::VarError::NotPresent) => {
            let api = crate::config::Config::read()?.api.ok_or_else(|| {
                Error::Input(
                    "the API's address: set CM_API or api in the user's cm config".to_owned(),
                )
            })?;
            (api, AddressSource::Config)
        }
        Err(error) => return Err(Error::Input(format!("CM_API: {error}"))),
    };
    let base = base.trim_end_matches('/');
    match private(base) {
        Ok(how) => Ok((base.to_owned(), how)),
        Err(why) => Err(Error::Address { source, why }),
    }
}

/// How what is sent to `base` stays private: over `https`, or over `http` to a loopback
/// IP address. A name such as `localhost` can resolve to another machine, so it is not one.
fn private(base: &str) -> Result<Private, AddressProblem> {
    let url = reqwest::Url::parse(base).map_err(|why| match why {
        NotAUrl::RelativeUrlWithoutBase => AddressProblem::NoScheme,
        why => AddressProblem::Unreadable {
            scheme: base.split(':').next().unwrap_or_default().to_owned(),
            why,
        },
    })?;
    // An IPv6 host is written in brackets.
    let loopback = url
        .host_str()
        .and_then(|host| {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host.parse::<std::net::IpAddr>().ok()
        })
        .is_some_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => Ok(Private::Https),
        "http" if loopback => Ok(Private::Loopback),
        scheme => Err(AddressProblem::Scheme(scheme.to_owned())),
    }
}

/// The first session the API accepts, and its source for a decision's provenance.
pub(crate) fn session(env: impl Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    ["CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID"]
        .into_iter()
        .find_map(|name| {
            let id = env(name)?;
            ((1..=128).contains(&id.len()) && id.as_bytes().iter().all(u8::is_ascii_graphic))
                .then_some((name, id))
        })
}

/// reqwest drops the token when a redirect leaves the API but would forward the trace
/// and session. A policy cannot change headers, so stop such redirects when sending either.
fn within_the_api(attempt: redirect::Attempt<'_>) -> redirect::Action {
    let api = attempt.previous().first().map(reqwest::Url::origin);
    if api.is_some_and(|api| api != attempt.url().origin()) {
        attempt.stop()
    } else {
        redirect::Policy::default().redirect(attempt)
    }
}

/// A client that sends `cm-version`, the caller's session if known and the token's bearer
/// header when given one. It waits a minute for an answer.
pub fn client(token: Option<&Token>) -> Result<Client, Error> {
    client_within(token, Duration::from_secs(60))
}

/// [`client`], waiting for `limit` instead.
pub fn client_within(token: Option<&Token>, limit: Duration) -> Result<Client, Error> {
    let (base, how) = address()?;
    let mut headers = HeaderMap::new();
    headers.insert("cm-version", HeaderValue::from_static(VERSION));
    if let Some((_, id)) = session(|name| std::env::var(name).ok())
        && let Ok(value) = HeaderValue::try_from(id)
    {
        headers.insert("cm-session", value);
    }
    if let Some(token) = token {
        let mut value = HeaderValue::from_str(&format!("Bearer {}", token.secret()))
            .map_err(|_| Error::Input(format!("{} is not a token", token.path().display())))?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    let http = match how {
        Private::Https => reqwest::Client::builder(),
        Private::Loopback => reqwest::Client::builder().no_proxy(),
    };
    let stay_within_api =
        telemetry::api_headers(&mut headers) || headers.contains_key("cm-session");
    let http = http
        .gzip(true)
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(15))
        .timeout(limit)
        .redirect(if stay_within_api {
            redirect::Policy::custom(within_the_api)
        } else {
            redirect::Policy::default()
        })
        .build()
        .map_err(|e| Error::Unreachable(e.to_string()))?;
    Ok(Client::new_with_client(&base, http))
}

/// A refusal as a person reads it: its code and sentence, and a closed claim's card.
impl std::fmt::Display for types::Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain(p) => write!(f, "{}: {}", p.code, p.sentence),
            Self::ClaimClosed(p) => write!(f, "{}: {} (card {})", p.code, p.sentence, p.card),
            Self::UpgradeRequired(p) => write!(f, "{}: {}", p.code, p.sentence),
        }
    }
}

/// One call's answer, or the error it comes to. An answer or a refusal that does not write
/// back as its body is no answer.
pub async fn call<T: Serialize>(
    operation: &'static str,
    sent: impl Future<Output = Result<ResponseValue<T>, Sent<types::Problem>>>,
) -> Result<T, Error> {
    let kept = async { (sent.await, BODY.with(std::cell::RefCell::take)) };
    let (sent, body) = BODY.scope(Default::default(), kept).await;
    let given = serde_json::from_slice(&body).unwrap_or_default();
    let unshaped = |e: serde_json::Error| Error::BadReply {
        operation,
        why: e.to_string(),
    };
    match sent {
        Ok(value) => crate::strict::exact(value.into_inner(), &given).map_err(unshaped),
        Err(Sent::ErrorResponse(answer)) => {
            let status = answer.status();
            let problem = crate::strict::exact(answer.into_inner(), &given).map_err(unshaped)?;
            Err(match problem {
                types::Problem::UpgradeRequired(p) => Error::Upgrade {
                    min: p.min_client,
                    sentence: p.sentence,
                },
                problem if status.is_server_error() => Error::Unavailable(problem.to_string()),
                problem if status == reqwest::StatusCode::UNAUTHORIZED => Error::Token(problem),
                problem => Error::Refused(problem),
            })
        }
        Err(Sent::InvalidResponsePayload(bytes, why)) => {
            Err(match crate::strict::unknown_key(operation, &bytes) {
                Some(key) => Error::UnknownKey { operation, key },
                None => Error::BadReply {
                    operation,
                    why: why.to_string(),
                },
            })
        }
        Err(Sent::CommunicationError(why)) if why.status().is_some_and(|s| s.is_server_error()) => {
            Err(Error::Unavailable(why.without_url().to_string()))
        }
        Err(Sent::CommunicationError(why) | Sent::ResponseBodyError(why)) => {
            // A request URL can contain a claim ID. Write failures can become release reasons.
            Err(Error::Unreachable(why.without_url().to_string()))
        }
        Err(Sent::UnexpectedResponse(answer)) => Err(Error::BadReply {
            operation,
            why: format!("status {}", answer.status()),
        }),
        Err(Sent::InvalidRequest(why) | Sent::Custom(why)) => Err(Error::Input(why)),
        Err(Sent::InvalidUpgrade(why)) => Err(Error::BadReply {
            operation,
            why: why.to_string(),
        }),
    }
}

/// The body of `path`'s answer as the API sent it, without a token, for a read that must
/// outlive the document this cm was built from.
pub async fn raw(operation: &'static str, path: &'static str) -> Result<Vec<u8>, Error> {
    let client = client(None)?;
    let url = format!("{}{path}", client.baseurl());
    let unreachable = |e: reqwest::Error| Error::Unreachable(e.without_url().to_string());
    let request = client.client().get(url).build().map_err(unreachable)?;
    let answer = send(client.client(), request, path)
        .await
        .map_err(unreachable)?;
    let status = answer.status();
    if status.is_server_error() {
        return Err(Error::Unavailable(format!("{operation}: status {status}")));
    }
    if !status.is_success() {
        return Err(Error::BadReply {
            operation,
            why: format!("status {status}"),
        });
    }
    Ok(answer.into_body())
}

/// Sends the same call again while the API gives no answer or a 5xx, for up to the
/// [`patience`]. `attempt` builds the call afresh each time, so a token renewed meanwhile
/// is the one sent.
pub async fn patiently<T, F, Fut>(attempt: F) -> Result<T, Error>
where
    F: FnMut() -> Result<Fut, Error>,
    Fut: Future<Output = Result<T, Error>>,
{
    patiently_with(attempt, || {}).await
}

/// [`patiently`] until `window.end`. Reserve an attempt at or after `window.start`
/// if the window fits. Use `Duration::ZERO..patience` for ordinary backoff.
pub(crate) async fn within<T, F, Fut>(window: Range<Duration>, attempt: F) -> Result<T, Error>
where
    F: FnMut() -> Result<Fut, Error>,
    Fut: Future<Output = Result<T, Error>>,
{
    resending(window, attempt, || {}, &tracing::Span::none()).await
}

/// Observe an unanswered attempt before retrying. A refusal on the retry only
/// describes that attempt, so some callers need to remember the earlier one.
pub(crate) async fn patiently_with<T, F, Fut>(
    attempt: F,
    on_retry: impl FnMut(),
) -> Result<T, Error>
where
    F: FnMut() -> Result<Fut, Error>,
    Fut: Future<Output = Result<T, Error>>,
{
    retrying(attempt, on_retry, &tracing::Span::none()).await
}

/// A start checks other workers before its first send. Scope the retry notice
/// independently so that check need not run under the start's span.
pub(crate) async fn retrying<T, F, Fut>(
    attempt: F,
    on_retry: impl FnMut(),
    retry_span: &tracing::Span,
) -> Result<T, Error>
where
    F: FnMut() -> Result<Fut, Error>,
    Fut: Future<Output = Result<T, Error>>,
{
    resending(Duration::ZERO..patience(), attempt, on_retry, retry_span).await
}

async fn resending<T, F, Fut>(
    window: Range<Duration>,
    mut attempt: F,
    mut on_retry: impl FnMut(),
    retry_span: &tracing::Span,
) -> Result<T, Error>
where
    F: FnMut() -> Result<Fut, Error>,
    Fut: Future<Output = Result<T, Error>>,
{
    let start = tokio::time::Instant::now();
    let mut wait = Duration::from_secs(1);
    loop {
        let sent = start.elapsed();
        match attempt()?.await {
            Err(error) if error.retried() => {
                let elapsed = start.elapsed();
                let remaining = window.end.saturating_sub(elapsed);
                // A delayed failure can consume the time for the next full wait,
                // or even arrive after the reserved retry was due.
                let backoff = if sent < window.start && !window.is_empty() {
                    wait.min(window.start.saturating_sub(elapsed))
                } else {
                    wait
                };
                if backoff >= remaining {
                    return Err(error);
                }
                on_retry();
                let delay = jittered(backoff, remaining - backoff);
                retry_span.in_scope(|| {
                    crate::run::logging::diagnostic!(
                        "{error}; sending again in {}s {}ms",
                        delay.as_secs(),
                        delay.subsec_millis()
                    );
                });
                tokio::time::sleep(delay).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
            answer => return answer,
        }
    }
}

fn jittered(wait: Duration, spare: Duration) -> Duration {
    let sample = getrandom::u32().unwrap_or_else(|error| {
        tracing::debug!(%error, "retrying without jitter");
        0
    });
    // Keep retries spread out even near the deadline, using at most half the time left
    // after the backoff.
    wait + (wait.min(spare) / 2).mul_f64(f64::from(sample) / f64::from(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::{Duration, Private, jittered, private};

    #[test]
    fn the_full_document_and_every_route_are_embedded() {
        let published: serde_json::Value =
            serde_json::from_str(include_str!("../openapi/cm-api.json")).unwrap();
        let paths = published["paths"].as_object().unwrap();
        let facts = &paths["/v1/epochs/{epoch}/facts"];
        assert_eq!(facts["get"]["operationId"], "get_facts");
        assert_eq!(facts["put"]["operationId"], "put_facts");
        for (path, item) in paths {
            for operation in item.as_object().unwrap().values() {
                assert_eq!(
                    super::route(operation["operationId"].as_str().unwrap()),
                    path
                );
            }
        }
        let embedded: serde_json::Value = serde_json::from_str(super::DOCUMENT).unwrap();
        assert_eq!(embedded, published);
    }

    #[test]
    fn retry_waits_spread_over_the_next_half_step() {
        let step = Duration::from_secs(8);
        for (spare, upper) in [(20, 12), (2, 9)] {
            let waits = [step; 20].map(|wait| jittered(wait, Duration::from_secs(spare)));
            for wait in waits {
                assert!(
                    (step..=Duration::from_secs(upper)).contains(&wait),
                    "{wait:?}"
                );
            }
            assert!(waits.iter().any(|wait| *wait != waits[0]), "{waits:?}");
        }
    }

    /// macOS answers only on 127.0.0.1, so a request to the rest of the range just times out.
    #[test]
    fn http_is_private_to_all_of_127_8_and_no_further() {
        for loopback in [
            "http://127.0.0.0",
            "http://127.0.0.2:80",
            "HTTP://127.255.255.254",
        ] {
            assert_eq!(private(loopback).unwrap(), Private::Loopback, "{loopback}");
        }
        for other in ["http://126.255.255.255", "http://128.0.0.0", "http://[::2]"] {
            assert!(private(other).is_err(), "{other}");
        }
        assert_eq!(private("https://127.0.0.1").unwrap(), Private::Https);
    }
}
