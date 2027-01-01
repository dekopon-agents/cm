//! One attempt at the live check's turn: a signed request to the gateway's check transport, which
//! holds it open until the turn ends and then says how it ended. No model judges a reply, and
//! the reply's text never comes back: only the status, and the `outcome` and `errorType`.

use std::error::Error as _;
use std::fmt;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

/// Time spent checking from the first request, including retries and open requests.
pub(super) const LIMIT: Duration = Duration::from_secs(10 * 60);
/// The most of an unknown body a notice quotes.
const QUOTED: usize = 200;

/// What came back.
#[derive(Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Heard {
    /// `200 {"outcome":"answered"}`: the turn finished. The only pass.
    Answered,
    /// `503 {"outcome":"busy"}`: another check is running.
    Busy,
    /// A 400, 401, 408 or 413: the gateway refused the request.
    Refused(u16),
    /// Anything else, as it came: a 502 with the turn's outcome, or what no contract names.
    Other {
        status: u16,
        outcome: Option<String>,
        error_type: Option<String>,
        /// The body, when it is not JSON naming an outcome.
        body: Option<String>,
    },
    /// No response within [`LIMIT`], or a connection error.
    NoAnswer(String),
}

impl Heard {
    fn read(status: u16, body: &[u8]) -> Self {
        // A body that is not a JSON object is quoted as it came, below.
        let object: Option<serde_json::Map<String, serde_json::Value>> =
            serde_json::from_slice(body).ok();
        let field = |key| object.as_ref()?.get(key)?.as_str().map(str::to_owned);
        let (outcome, error_type) = (field("outcome"), field("errorType"));
        // Exactly `{"outcome":"<label>"}`, with no other key.
        let only = |label: &str| {
            object.as_ref().is_some_and(|o| o.len() == 1) && outcome.as_deref() == Some(label)
        };
        match status {
            200 if only("answered") => Self::Answered,
            503 if only("busy") => Self::Busy,
            _ => {
                // An object of `outcome` and `errorType` alone says all it holds; any other
                // body is quoted.
                let said = outcome.is_some()
                    && object.as_ref().is_some_and(|o| {
                        o.iter().all(|(key, value)| match key.as_str() {
                            "outcome" => true,
                            "errorType" => value.is_string(),
                            _ => false,
                        })
                    });
                let quoted = (!said && !body.is_empty())
                    .then(|| String::from_utf8_lossy(body).chars().take(QUOTED).collect());
                Self::Other {
                    status,
                    outcome,
                    error_type,
                    body: quoted,
                }
            }
        }
    }
}

impl fmt::Display for Heard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Answered => f.write_str("answered"),
            Self::Busy => f.write_str("busy (HTTP 503)"),
            Self::Refused(status) => write!(f, "refused (HTTP {status})"),
            Self::Other {
                status,
                outcome,
                error_type,
                body,
            } => {
                write!(f, "HTTP {status}")?;
                if let Some(outcome) = outcome {
                    write!(f, ", outcome {outcome}")?;
                }
                if let Some(error_type) = error_type {
                    write!(f, ", errorType {error_type}")?;
                }
                match body {
                    Some(body) => write!(f, ", body {body:?}"),
                    None => Ok(()),
                }
            }
            Self::NoAnswer(why) => write!(f, "no answer: {why}"),
        }
    }
}

/// HMAC-SHA256 of `message` keyed by `key` (RFC 2104).
fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        block[..hashed.len()].copy_from_slice(&hashed);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .to_vec()
}

/// The `x-hub-signature-256` header of `body`.
fn signature(secret: &[u8], body: &[u8]) -> String {
    format!("sha256={}", crate::hex(&hmac(secret, body)))
}

/// The exact bytes signed and sent: `text` and `timestamp`, and nothing else.
fn body(text: &str, timestamp: u64) -> Vec<u8> {
    serde_json::json!({"text": text, "timestamp": timestamp})
        .to_string()
        .into_bytes()
}

/// Sends one signed check to `url` and waits up to `limit` for how the turn ended. A redirect is
/// an answer, not followed: the signed request goes to the URL the settings name and no other.
pub(super) async fn ask(
    url: String,
    secret: Vec<u8>,
    text: String,
    timestamp: u64,
    limit: Duration,
) -> Heard {
    let body = body(&text, timestamp);
    let sent = async {
        // The client holds no signing key. Each request gets its own signature and time left.
        static HTTP: OnceCell<reqwest::Client> = OnceCell::const_new();
        let http = HTTP
            .get_or_try_init(|| async {
                reqwest::Client::builder()
                    .no_gzip()
                    .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
            })
            .await?;
        let response = http
            .post(&url)
            .timeout(limit)
            .header("content-type", "application/json")
            .header("x-hub-signature-256", signature(&secret, &body))
            .body(body)
            .send()
            .await?;
        let status = response.status().as_u16();
        // A refusal is final even if the gateway never finishes sending its body.
        Ok::<_, reqwest::Error>(match status {
            400 | 401 | 408 | 413 => Heard::Refused(status),
            _ => Heard::read(status, &response.bytes().await?),
        })
    };
    match sent.await {
        Ok(heard) => heard,
        Err(e) if e.is_timeout() => Heard::NoAnswer(format!("none within {limit:?}")),
        Err(e) => Heard::NoAnswer(causes(e)),
    }
}

/// What went wrong with a request, down to its cause, without the URL.
pub(super) fn causes(e: reqwest::Error) -> String {
    let e = e.without_url();
    let mut why = e.to_string();
    let mut cause = e.source();
    while let Some(next) = cause {
        why.push_str(&format!(": {next}"));
        cause = next.source();
    }
    why
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_turn_has_a_ten_minute_limit() {
        assert_eq!(LIMIT, Duration::from_secs(600));
    }

    #[test]
    fn the_hmac_matches_rfc_4231() {
        let short = hmac(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            crate::hex(&short),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let long = hmac(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            crate::hex(&long),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        // Exactly one block, checked with Python's hmac.digest(b"a" * 64, b"ping", "sha256").
        let block = hmac(&[b'a'; 64], b"ping");
        assert_eq!(
            crate::hex(&block),
            "62b80bf4a12f3b1c356052b86e3f03f162ce3e879361da2182d24aee8ba163d6"
        );
    }

    #[test]
    fn the_body_holds_text_and_an_integer_timestamp_only() {
        assert_eq!(
            body("ping", 1_765_000_000),
            br#"{"text":"ping","timestamp":1765000000}"#
        );
        let signed = signature(b"s3cret", &body("ping", 1_765_000_000));
        let hex = signed.strip_prefix("sha256=").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[test]
    fn only_200_answered_passes_and_the_rest_come_back_as_they_came() {
        let other =
            |status, outcome: Option<&str>, error: Option<&str>, body: Option<&str>| Heard::Other {
                status,
                outcome: outcome.map(str::to_owned),
                error_type: error.map(str::to_owned),
                body: body.map(str::to_owned),
            };
        let cases: [(u16, &str, Heard); 11] = [
            (200, r#"{"outcome":"answered"}"#, Heard::Answered),
            (503, r#"{"outcome":"busy"}"#, Heard::Busy),
            (
                502,
                r#"{"outcome":"failed","errorType":"model"}"#,
                other(502, Some("failed"), Some("model"), None),
            ),
            (
                502,
                r#"{"outcome":"timeout"}"#,
                other(502, Some("timeout"), None, None),
            ),
            (
                200,
                r#"{"outcome":"declined"}"#,
                other(200, Some("declined"), None, None),
            ),
            // Only the exact success object passes.
            (
                200,
                r#"{"outcome":"answered","errorType":"model"}"#,
                other(200, Some("answered"), Some("model"), None),
            ),
            (
                200,
                r#"{"outcome":"answered","extra":1}"#,
                other(
                    200,
                    Some("answered"),
                    None,
                    Some(r#"{"outcome":"answered","extra":1}"#),
                ),
            ),
            (
                503,
                r#"{"outcome":"busy","errorType":"queue"}"#,
                other(503, Some("busy"), Some("queue"), None),
            ),
            (307, "", other(307, None, None, None)),
            (200, "", other(200, None, None, None)),
            (500, "oops", other(500, None, None, Some("oops"))),
        ];
        for (status, body, heard) in cases {
            assert_eq!(
                Heard::read(status, body.as_bytes()),
                heard,
                "{status} {body}"
            );
        }
        assert_eq!(
            other(502, Some("failed"), Some("model"), None).to_string(),
            "HTTP 502, outcome failed, errorType model"
        );
    }

    #[tokio::test]
    async fn a_gateway_that_never_answers_is_no_answer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/webhooks/check", listener.local_addr().unwrap());
        // Accepts, reads nothing back, and holds the connection open.
        let held = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
            drop(stream);
        });
        let heard = ask(
            url,
            b"s3cret".to_vec(),
            "ping".to_owned(),
            1,
            Duration::from_millis(300),
        )
        .await;
        held.abort();
        assert_eq!(heard, Heard::NoAnswer("none within 300ms".to_owned()));
        assert!(heard.to_string().starts_with("no answer"));
    }
}
