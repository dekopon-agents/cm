//! The client generated from `openapi/cm-api.json`, and the one way every command calls
//! it: with `cm-version` on every request, a token read from its file for that call
//! only, and any answer outside the document turned into an error that names it.

use std::future::Future;
use std::time::Duration;

use progenitor_client::{ClientHooks, ClientInfo, Error as Sent, OperationInfo, ResponseValue};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};

use crate::error::Error;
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

/// The document the client was generated from.
pub const DOCUMENT: &str = include_str!("../openapi/cm-api.json");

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

/// A 5xx is the API failing, whatever its body: one that holds no `Problem`, as a
/// gateway's empty or HTML page, is turned into the status error it is, so the call is
/// sent again like any 5xx and never read as an answer outside the document.
impl ClientHooks for Client {
    async fn exec(
        &self,
        request: reqwest::Request,
        _info: &OperationInfo,
    ) -> reqwest::Result<reqwest::Response> {
        let answer = self.client().execute(request).await?;
        if !answer.status().is_server_error() {
            return Ok(answer);
        }
        let (status, headers) = (answer.status(), answer.headers().clone());
        let body = answer.bytes().await?.to_vec();
        let problem = serde_json::from_slice::<types::Problem>(&body).is_ok();
        let mut kept = http::Response::new(body);
        *kept.status_mut() = status;
        *kept.headers_mut() = headers;
        let kept = reqwest::Response::from(kept);
        match problem {
            true => Ok(kept),
            false => kept.error_for_status(),
        }
    }
}

/// The API's address, `CM_API`.
pub fn base() -> Result<String, Error> {
    let base = std::env::var("CM_API")
        .map_err(|_| Error::Input("CM_API is not set: the API's address".to_owned()))?;
    Ok(base.trim_end_matches('/').to_owned())
}

/// A client that sends `cm-version`, and the token's bearer header when given one.
pub fn client(token: Option<&Token>) -> Result<Client, Error> {
    let mut headers = HeaderMap::new();
    headers.insert("cm-version", HeaderValue::from_static(VERSION));
    if let Some(token) = token {
        let mut value = HeaderValue::from_str(&format!("Bearer {}", token.secret()))
            .map_err(|_| Error::Input(format!("{} is not a token", token.path().display())))?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
    let http = reqwest::Client::builder()
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| Error::Unreachable(e.to_string()))?;
    Ok(Client::new_with_client(&base()?, http))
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

/// One call's answer, or the error it comes to.
pub async fn call<T>(
    operation: &'static str,
    sent: impl Future<Output = Result<ResponseValue<T>, Sent<types::Problem>>>,
) -> Result<T, Error> {
    match sent.await {
        Ok(value) => Ok(value.into_inner()),
        Err(Sent::ErrorResponse(answer)) => {
            let status = answer.status();
            Err(match answer.into_inner() {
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
            Err(Error::Unreachable(why.to_string()))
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

/// Sends the same call again while the API gives no answer or a 5xx, for up to the
/// [`patience`]. `attempt` builds the call afresh each time, so a token renewed meanwhile
/// is the one sent.
pub async fn patiently<T, F, Fut>(mut attempt: F) -> Result<T, Error>
where
    F: FnMut() -> Result<Fut, Error>,
    Fut: Future<Output = Result<T, Error>>,
{
    let (start, patience) = (tokio::time::Instant::now(), patience());
    let mut wait = Duration::from_secs(1);
    loop {
        match attempt()?.await {
            Err(error) if error.retried() && start.elapsed() + wait < patience => {
                eprintln!("{error}; sending again in {}s", wait.as_secs());
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
            answer => return answer,
        }
    }
}
