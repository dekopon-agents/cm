//! What a deploy waits on: its live checks beyond Argo CD's and the pods', and its client's
//! release. Each is a [`Condition`] with a status, a one-line reason and when the status last
//! changed. A driver reads one and says how it stands ([`Read`]); a read that fails is `unknown`,
//! never `true`. [`http`] takes values already filled in and knows nothing of deploys.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{now, stuck, turn};

/// How long an `http` check waits for its answer. The pass waits with it.
const ANSWER: Duration = Duration::from_secs(10);
/// The most of a value found that a reason quotes.
const QUOTED: usize = 200;

/// One check of a deploy's `after` list.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum After {
    Http(Http),
    Probe(Probe),
    Turn(Turn),
}

/// Whether a JSON answer holds a value.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Http {
    /// Asked with GET; a template, as the pin lines are.
    pub(super) url: String,
    /// Files each holding one header, `Name: value`.
    #[serde(default)]
    pub(super) header_files: Vec<PathBuf>,
    /// The JSON pointer to the value in the answer.
    pub(super) pointer: String,
    /// What the value must be: its text when it is a string, else its JSON. A template.
    pub(super) equals: String,
}

/// Whether a workflow's push run for the merge commit succeeded.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Probe {
    pub(super) workflow: String,
}

/// Whether the gateway answers one signed turn.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Turn {
    /// The gateway's check transport, ending in `/webhooks/check`.
    pub(super) url: String,
    /// A file holding the check's shared secret.
    pub(super) secret_file: PathBuf,
    /// The message the turn is asked.
    pub(super) text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Http,
    Probe,
    Turn,
}

impl After {
    pub(super) fn kind(&self) -> Kind {
        match self {
            Self::Http(_) => Kind::Http,
            Self::Probe(_) => Kind::Probe,
            Self::Turn(_) => Kind::Turn,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Http => "the http check",
            Self::Probe => "the probe",
            Self::Turn => "one real turn",
        })
    }
}

/// What a look at a condition found, each with its reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Read {
    Met(String),
    /// It was read, and does not hold yet.
    Unmet(String),
    /// It was read, and never will hold.
    Ended(String),
    /// It could not be read.
    Unread(String),
    /// Argo CD or the forge gave no answer at all: the time does not count.
    Silent(String),
}

impl Read {
    pub(super) fn reason(&self) -> String {
        let (Self::Met(why)
        | Self::Unmet(why)
        | Self::Ended(why)
        | Self::Unread(why)
        | Self::Silent(why)) = self;
        stuck::one_line(why)
    }

    fn status(&self) -> Status {
        match self {
            Self::Met(_) => Status::True,
            Self::Unmet(_) | Self::Ended(_) => Status::False,
            Self::Unread(_) | Self::Silent(_) => Status::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    True,
    False,
    Unknown,
}

/// Where a condition stands, as `deploy.json` keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Condition {
    name: String,
    status: Status,
    reason: String,
    /// When the status last changed, in Unix seconds.
    since: u64,
}

impl Condition {
    /// The condition `name` as `read` found it. The time stays while the status does.
    pub(super) fn new(was: Option<&Self>, name: String, read: &Read) -> Self {
        let status = read.status();
        let since = was
            .filter(|was| was.name == name && was.status == status)
            .map_or_else(now, |was| was.since);
        Self {
            name,
            status,
            reason: read.reason(),
            since,
        }
    }

    pub(super) fn is(&self, name: &str) -> bool {
        self.name == name
    }

    pub(super) fn reason(&self) -> &str {
        &self.reason
    }

    pub(super) fn since(&self) -> u64 {
        self.since
    }
}

/// The bytes of a file a setting names, its trailing newline trimmed.
pub(super) fn key(file: &Path) -> Result<Vec<u8>, String> {
    let mut bytes = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    while bytes.last().is_some_and(|b| matches!(b, b'\n' | b'\r')) {
        bytes.pop();
    }
    Ok(bytes)
}

/// The text of a file a setting names, its trailing newline trimmed.
pub(super) fn secret(file: &Path) -> Result<String, String> {
    String::from_utf8(key(file)?).map_err(|e| format!("{}: {e}", file.display()))
}

/// The header each of `files` holds, `Name: value`.
pub(super) fn headers(files: &[PathBuf]) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for path in files {
        let wrong = |why: &dyn fmt::Display| format!("{}: {why}", path.display());
        let text = secret(path)?;
        let (name, value) = text
            .trim()
            .split_once(':')
            .ok_or_else(|| wrong(&"not Name: value"))?;
        let name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|e| wrong(&e))?;
        let mut value = HeaderValue::from_str(value.trim()).map_err(|e| wrong(&e))?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    Ok(headers)
}

/// Asks `url` once, with the headers `header_files` hold: met when it answers 200 with JSON
/// whose value at `pointer` is `equals`. The headers go to `url` alone: a redirect is an answer,
/// not followed. No reason names the URL, which may hold a secret.
pub(super) async fn http(url: &str, header_files: &[PathBuf], pointer: &str, equals: &str) -> Read {
    let headers = match headers(header_files) {
        Ok(headers) => headers,
        Err(why) => return Read::Unread(why),
    };
    let answer = async {
        let http = reqwest::Client::builder()
            .no_gzip()
            .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
            .timeout(ANSWER)
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let response = http.get(url).send().await?;
        let status = response.status().as_u16();
        Ok::<_, reqwest::Error>((status, response.bytes().await?))
    };
    match answer.await {
        Ok((200, body)) => found(&body, pointer, equals),
        Ok((status, _)) => Read::Unread(format!("it answered HTTP {status}")),
        Err(e) if e.is_timeout() => Read::Unread(format!("no answer within {ANSWER:?}")),
        Err(e) => Read::Unread(format!("no answer: {}", turn::causes(e))),
    }
}

/// Whether the value at `pointer` in the JSON `body` is `equals`.
fn found(body: &[u8], pointer: &str, equals: &str) -> Read {
    let body: Value = match serde_json::from_slice(body) {
        Ok(body) => body,
        Err(e) => return Read::Unread(format!("it answered HTTP 200 with what is not JSON: {e}")),
    };
    let value = match body.pointer(pointer) {
        None => return Read::Unmet(format!("the answer has no value at {pointer:?}")),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    if value == equals {
        return Read::Met(format!("{pointer} is {equals:?}"));
    }
    let quoted: String = value.chars().take(QUOTED).collect();
    Read::Unmet(format!("{pointer} is {quoted:?}, not {equals:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_compared_as_its_text_or_its_json() {
        let body = br#"{"version": "0.123.0", "ready": true, "of": {"a/b": [1, 2]}, "no": null}"#;
        for (pointer, equals) in [
            ("/version", "0.123.0"),
            ("/ready", "true"),
            ("/of/a~1b", "[1,2]"),
            ("/of/a~1b/1", "2"),
            ("/no", "null"),
        ] {
            let read = found(body, pointer, equals);
            assert!(matches!(read, Read::Met(_)), "{pointer}: {read:?}");
        }
        assert_eq!(
            found(body, "/version", "0.124.0"),
            Read::Unmet("/version is \"0.123.0\", not \"0.124.0\"".to_owned())
        );
        for pointer in ["/gone", "version"] {
            let read = found(body, pointer, "0.123.0");
            assert!(matches!(read, Read::Unmet(_)), "{pointer}: {read:?}");
        }
        for body in ["", "<html>", "{\"version\": \"0.123.0\""] {
            let read = found(body.as_bytes(), "/version", "0.123.0");
            assert!(matches!(read, Read::Unread(_)), "{body}: {read:?}");
        }
    }

    #[test]
    fn a_condition_keeps_its_time_while_its_status_stays_and_its_reason_on_one_line() {
        let read = |why: &str| Read::Unmet(why.to_owned());
        let was = Condition {
            since: 5,
            ..Condition::new(None, "a".to_owned(), &read("first\n  look"))
        };
        assert_eq!(was.reason, "first look");
        let same = Condition::new(Some(&was), "a".to_owned(), &read("second"));
        assert_eq!((same.since, same.reason.as_str()), (5, "second"));
        let unread = Read::Unread("gone".to_owned());
        let changed = Condition::new(Some(&was), "a".to_owned(), &unread);
        assert_eq!(changed.status, Status::Unknown);
        assert!(changed.since > 5);
        assert!(Condition::new(Some(&was), "b".to_owned(), &read("x")).since > 5);
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_and_a_missing_header_file_sends_nothing() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/health", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let header = dir.path().join("header");
        let read = http(&url, std::slice::from_ref(&header), "/version", "1").await;
        assert!(
            matches!(&read, Read::Unread(why) if why.contains("header")),
            "{read:?}"
        );
        fs::write(&header, "X-Proxy-Id: abc\n").unwrap();
        // The first connection is the check made with the header; following it would hang on a
        // second one, which nothing takes.
        let to = url.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let n = stream.read(&mut request).await.unwrap();
            let answer = format!("HTTP/1.1 307 X\r\nlocation: {to}\r\ncontent-length: 0\r\n\r\n");
            stream.write_all(answer.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&request[..n]).to_lowercase()
        });
        let read = http(&url, &[header], "/version", "1").await;
        assert_eq!(read, Read::Unread("it answered HTTP 307".to_owned()));
        assert!(server.await.unwrap().contains("x-proxy-id: abc"));
    }
}
