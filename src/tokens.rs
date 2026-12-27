//! The signing key, and the tokens minted from it. A token is a JWT signed with
//! Ed25519 carrying exactly the claims the API reads: `scope`, `epoch` and `lane` where
//! the scope is bound to them, `sub` and `exp`. A token's text is never printed, never
//! an argument and never in an error.

use std::fmt;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::pkcs8::{DecodePrivateKey, EncodePrivateKey, spki::der::pem::LineEnding};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier};
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::id::Id;

/// What a renewed token is good for.
pub const RENEWED: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Read,
    Operate,
    Plan,
    Work,
    Run,
    Admin,
    Adjudicate,
    Label,
}

/// What a token speaks for: `work` is bound to an epoch and a lane, `run`, `label` and
/// `adjudicate` to an epoch, the others to neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    Read,
    Operate,
    Plan,
    Work { epoch: Id, lane: Id },
    Run { epoch: Id },
    Admin,
    Adjudicate { epoch: Id },
    Label { epoch: Id },
}

impl Grant {
    /// The scope's grant for `epoch`, with the lane a `work` token needs and only it.
    pub fn new(scope: Scope, epoch: &Id, lane: Option<Id>) -> Result<Self, Error> {
        match (scope, lane) {
            (Scope::Work, Some(lane)) => Ok(Self::Work {
                epoch: epoch.clone(),
                lane,
            }),
            (Scope::Work, None) => Err(Error::Input("a work token needs --lane".to_owned())),
            (
                Scope::Read
                | Scope::Operate
                | Scope::Plan
                | Scope::Run
                | Scope::Admin
                | Scope::Adjudicate
                | Scope::Label,
                Some(_),
            ) => Err(Error::Input(
                "only a work token is bound to a lane".to_owned(),
            )),
            (Scope::Read, None) => Ok(Self::Read),
            (Scope::Operate, None) => Ok(Self::Operate),
            (Scope::Plan, None) => Ok(Self::Plan),
            (Scope::Run, None) => Ok(Self::Run {
                epoch: epoch.clone(),
            }),
            (Scope::Admin, None) => Ok(Self::Admin),
            (Scope::Adjudicate, None) => Ok(Self::Adjudicate {
                epoch: epoch.clone(),
            }),
            (Scope::Label, None) => Ok(Self::Label {
                epoch: epoch.clone(),
            }),
        }
    }

    /// The file name it is kept under: the lane for `work`, otherwise the scope.
    pub fn name(&self) -> &str {
        match self {
            Self::Read => "read",
            Self::Operate => "operate",
            Self::Plan => "plan",
            Self::Work { lane, .. } => lane.as_str(),
            Self::Run { .. } => "run",
            Self::Admin => "admin",
            Self::Adjudicate { .. } => "adjudicate",
            Self::Label { .. } => "label",
        }
    }
}

/// The claims as they travel. `Claims::grant` is the only way to read one.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    scope: Scope,
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lane: Option<String>,
    sub: String,
    exp: u64,
}

impl Claims {
    fn new(grant: &Grant, sub: &str, exp: u64) -> Self {
        let (scope, epoch, lane) = match grant {
            Grant::Read => (Scope::Read, None, None),
            Grant::Operate => (Scope::Operate, None, None),
            Grant::Plan => (Scope::Plan, None, None),
            Grant::Work { epoch, lane } => (Scope::Work, Some(epoch), Some(lane)),
            Grant::Run { epoch } => (Scope::Run, Some(epoch), None),
            Grant::Admin => (Scope::Admin, None, None),
            Grant::Adjudicate { epoch } => (Scope::Adjudicate, Some(epoch), None),
            Grant::Label { epoch } => (Scope::Label, Some(epoch), None),
        };
        Self {
            scope,
            epoch: epoch.map(|e| e.to_string()),
            lane: lane.map(|l| l.to_string()),
            sub: sub.to_owned(),
            exp,
        }
    }

    fn grant(&self) -> Result<Grant, String> {
        let id = |text: &Option<String>, what: &str| {
            let text = text.as_deref().ok_or(format!("no {what}"))?;
            text.parse::<Id>()
        };
        match (self.scope, &self.epoch, &self.lane) {
            (Scope::Work, _, _) => Ok(Grant::Work {
                epoch: id(&self.epoch, "epoch")?,
                lane: id(&self.lane, "lane")?,
            }),
            (Scope::Run, _, None) => Ok(Grant::Run {
                epoch: id(&self.epoch, "epoch")?,
            }),
            (Scope::Read, None, None) => Ok(Grant::Read),
            (Scope::Operate, None, None) => Ok(Grant::Operate),
            (Scope::Plan, None, None) => Ok(Grant::Plan),
            (Scope::Admin, None, None) => Ok(Grant::Admin),
            (Scope::Adjudicate, _, None) => Ok(Grant::Adjudicate {
                epoch: id(&self.epoch, "epoch")?,
            }),
            (Scope::Label, _, None) => Ok(Grant::Label {
                epoch: id(&self.epoch, "epoch")?,
            }),
            (
                Scope::Read
                | Scope::Operate
                | Scope::Plan
                | Scope::Run
                | Scope::Admin
                | Scope::Adjudicate
                | Scope::Label,
                _,
                _,
            ) => Err("a claim its scope does not take".to_owned()),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    alg: String,
    typ: String,
}

/// A token and its source for diagnostics.
pub struct Token {
    path: PathBuf,
    secret: String,
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Token({})", self.path.display())
    }
}

impl Token {
    /// The token kept for `name` in `epoch`'s folder, read now.
    pub fn read(epoch: &Id, name: &str) -> Result<Self, Error> {
        let path = folder(epoch)?.join(format!("{name}.jwt"));
        let secret = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        Ok(Self {
            secret: secret.trim().to_owned(),
            path,
        })
    }

    /// A loop retry after the adjudicator removed its session directory. Use
    /// the same epoch grant for this request alone, without another token file.
    pub(crate) fn adjudication_retry(epoch: &Id, key: &Path) -> Result<Self, Error> {
        let grant = Grant::Adjudicate {
            epoch: epoch.clone(),
        };
        let claims = Claims::new(&grant, grant.name(), ends(now(), 300)?);
        Ok(Self {
            path: key.to_owned(),
            secret: sign(&read_key(key)?, &claims)?,
        })
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// `CM_TOKEN_DIR`, or `~/.config/cm/tokens`.
pub fn root() -> Result<PathBuf, Error> {
    match (std::env::var_os("CM_TOKEN_DIR"), std::env::var_os("HOME")) {
        (Some(dir), _) => Ok(PathBuf::from(dir)),
        (None, Some(home)) => Ok(PathBuf::from(home).join(".config/cm/tokens")),
        (None, None) => Err(Error::Input(
            "neither CM_TOKEN_DIR nor HOME is set".to_owned(),
        )),
    }
}

pub fn folder(epoch: &Id) -> Result<PathBuf, Error> {
    Ok(root()?.join(epoch.as_str()))
}

/// Every epoch whose folder holds a `read` token, by name.
pub fn readable() -> Result<Vec<Id>, Error> {
    let root = root()?;
    let mut epochs = Vec::new();
    for entry in std::fs::read_dir(&root).map_err(|e| Error::io(&root, e))? {
        let entry = entry.map_err(|e| Error::io(&root, e))?;
        if let Some(Ok(epoch)) = entry.file_name().to_str().map(str::parse::<Id>)
            && entry.path().join("read.jwt").is_file()
        {
            epochs.push(epoch);
        }
    }
    epochs.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(epochs)
}

/// Every epoch with a token folder, whichever tokens it holds. An entry that can't be
/// looked at is an error, never an epoch left out.
pub(crate) fn folders() -> Result<Vec<Id>, Error> {
    let root = root()?;
    let entries = match std::fs::read_dir(&root) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.map_err(|e| Error::io(&root, e))?,
    };
    let mut epochs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(&root, e))?;
        let Some(Ok(epoch)) = entry.file_name().to_str().map(str::parse::<Id>) else {
            continue;
        };
        let path = entry.path();
        if std::fs::metadata(&path)
            .map_err(|e| Error::io(&path, e))?
            .is_dir()
        {
            epochs.push(epoch);
        }
    }
    epochs.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(epochs)
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A length of time: a whole number, possibly negative, then `s`, `m`, `h` or `d`.
pub fn seconds(text: &str) -> Result<i64, String> {
    let unit = match text.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 60 * 60,
        Some('d') => 24 * 60 * 60,
        _ => return Err(format!("{text:?} is not a duration such as 30m, 6h or -1h")),
    };
    let count: i64 = text[..text.len() - 1]
        .parse()
        .map_err(|_| format!("{text:?} is not a duration such as 30m, 6h or -1h"))?;
    count
        .checked_mul(unit)
        .ok_or(format!("{text:?} is too long"))
}

/// `now` moved by `by` seconds, as an `exp`. One in the past is allowed, for a test.
pub fn ends(now: u64, by: i64) -> Result<u64, Error> {
    now.checked_add_signed(by)
        .filter(|end| *end > 0)
        .ok_or(Error::Input("that expiry is before 1970".to_owned()))
}

/// Writes `bytes` to `path` as mode 0600, through a file beside it and one rename, so
/// a reader sees the old file or the new one and never part of either.
fn put(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let fresh = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let side = path.with_extension(format!("{fresh}.part"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&side)
        .map_err(|e| Error::io(&side, e))?;
    file.write_all(bytes).map_err(|e| Error::io(&side, e))?;
    file.sync_all().map_err(|e| Error::io(&side, e))?;
    std::fs::rename(&side, path).map_err(|e| Error::io(path, e))
}

/// Makes the token folders mode 0700.
pub fn make_folder(path: &Path) -> Result<(), Error> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| Error::io(path, e))
}

/// A new signing key at `path`, which must not exist yet. Returns the public half as
/// the API takes it: 32 bytes in unpadded base64url.
pub fn new_key(path: &Path) -> Result<String, Error> {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let key = SigningKey::from_bytes(&secret);
    let pem = key
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|e| Error::Input(format!("the key does not encode: {e}")))?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        make_folder(parent)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::io(path, e))?;
    file.write_all(pem.as_bytes())
        .map_err(|e| Error::io(path, e))?;
    Ok(public(&key))
}

pub fn public(key: &SigningKey) -> String {
    URL_SAFE_NO_PAD.encode(key.verifying_key().as_bytes())
}

pub fn read_key(path: &Path) -> Result<SigningKey, Error> {
    let pem = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    SigningKey::from_pkcs8_pem(&pem)
        .map_err(|e| Error::Input(format!("{} is not an Ed25519 key: {e}", path.display())))
}

fn encode(part: &impl Serialize) -> Result<String, Error> {
    let json = serde_json::to_vec(part).map_err(|e| Error::Input(e.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

fn sign(key: &SigningKey, claims: &Claims) -> Result<String, Error> {
    let head = Head {
        alg: "EdDSA".to_owned(),
        typ: "JWT".to_owned(),
    };
    let signed = format!("{}.{}", encode(&head)?, encode(claims)?);
    let signature = key.sign(signed.as_bytes());
    Ok(format!(
        "{signed}.{}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    ))
}

/// The claims of a token `key` signed, read without looking at `exp`.
fn verified(key: &SigningKey, token: &str) -> Result<Claims, String> {
    let mut parts = token.split('.');
    let (Some(head), Some(body), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("not a compact JWT".to_owned());
    };
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|e| e.to_string());
    let head: Head = crate::strict::from_slice(&decode(head)?).map_err(|e| e.to_string())?;
    if head.alg != "EdDSA" || head.typ != "JWT" {
        return Err(format!("signed with {}, not EdDSA", head.alg));
    }
    let signature = Signature::from_slice(&decode(signature)?).map_err(|e| e.to_string())?;
    let signed = &token[..token.len() - token.rsplit('.').next().map_or(0, str::len) - 1];
    key.verifying_key()
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| "not signed by this key".to_owned())?;
    crate::strict::from_slice(&decode(body)?).map_err(|e| e.to_string())
}

/// Mints a token for `grant`, good for `by` seconds from now, into `epoch`'s folder.
/// Returns the file it wrote.
pub fn mint(
    key: &SigningKey,
    epoch: &Id,
    grant: &Grant,
    sub: &str,
    by: i64,
) -> Result<PathBuf, Error> {
    mint_in(&root()?, key, epoch, grant, sub, by)
}

/// `mint`, into `<root>/<epoch>/` rather than the token folder this process reads: the
/// folder the runner hands a session it starts.
pub fn mint_in(
    root: &Path,
    key: &SigningKey,
    epoch: &Id,
    grant: &Grant,
    sub: &str,
    by: i64,
) -> Result<PathBuf, Error> {
    let exp = ends(now(), by)?;
    let token = sign(key, &Claims::new(grant, sub, exp))?;
    let dir = root.join(epoch.as_str());
    make_folder(root)?;
    make_folder(&dir)?;
    let path = dir.join(format!("{}.jwt", grant.name()));
    put(&path, token.as_bytes())?;
    Ok(path)
}

/// Mints again, with the same claims and a fresh day, every token file in `epoch`'s
/// folder that ends within `within` seconds, an ended one included. It makes no file
/// that is not there already, and leaves an `admin` token as it is, naming it in the log:
/// a person mints one for an act and deletes it after. Returns the files it wrote.
pub fn renew(key: &SigningKey, epoch: &Id, within: i64) -> Result<Vec<PathBuf>, Error> {
    let dir = folder(epoch)?;
    let entries = std::fs::read_dir(&dir).map_err(|e| Error::io(&dir, e))?;
    let mut due = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| Error::io(&dir, e))?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jwt") {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let claims = verified(key, text.trim())
            .map_err(|why| Error::Input(format!("{}: {why}", path.display())))?;
        let grant = claims
            .grant()
            .map_err(|why| Error::Input(format!("{}: {why}", path.display())))?;
        if i128::from(claims.exp) > i128::from(now()) + i128::from(within) {
            continue;
        }
        if grant == Grant::Admin {
            tracing::info!(
                file = %path.display(),
                expires_at = claims.exp,
                "admin token left as it is: never renewed, delete it after the act"
            );
            continue;
        }
        due.push((path, claims, grant));
    }
    let exp = ends(now(), RENEWED)?;
    due.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, claims, grant) in &due {
        put(
            path,
            sign(key, &Claims::new(grant, &claims.sub, exp))?.as_bytes(),
        )?;
        let lane = match grant {
            Grant::Work { lane, .. } => Some(lane.as_str()),
            _ => None,
        };
        tracing::info!(
            token = grant.name(),
            lane,
            expires_at = exp,
            "token renewed"
        );
    }
    Ok(due.into_iter().map(|(path, _, _)| path).collect())
}

#[cfg(test)]
mod tests {
    use super::{Claims, Grant, SigningKey, seconds, sign, verified};
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn key(byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[byte; 32])
    }

    #[test]
    fn a_minted_token_verifies_with_the_public_key_and_carries_the_claims() {
        let grant = Grant::Work {
            epoch: "demo".parse().unwrap(),
            lane: "lane-a".parse().unwrap(),
        };
        let token = sign(&key(7), &Claims::new(&grant, "tester", 4_000_000_000)).unwrap();
        let claims = verified(&key(7), &token).unwrap();
        assert_eq!(claims.grant().unwrap(), grant);
        assert_eq!((claims.sub.as_str(), claims.exp), ("tester", 4_000_000_000));
        let body = token.split('.').nth(1).unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
        let keys: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["epoch", "exp", "lane", "scope", "sub"]);
        let head = token.split('.').next().unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.decode(head).unwrap(),
            br#"{"alg":"EdDSA","typ":"JWT"}"#
        );
    }

    #[test]
    fn a_token_from_another_key_or_tampered_does_not_verify() {
        let token = sign(&key(7), &Claims::new(&Grant::Read, "tester", 10)).unwrap();
        assert!(verified(&key(8), &token).is_err());
        let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
        parts[1] = URL_SAFE_NO_PAD.encode(br#"{"scope":"admin","sub":"tester","exp":10}"#);
        assert!(verified(&key(7), &parts.join(".")).is_err());
    }

    /// A binding a scope lacks is left out of the token, never sent as `null`: the API refuses
    /// a `plan`, `read` or `admin` token carrying an epoch, and an explicit `null` binding.
    #[test]
    fn unbound_scopes_carry_no_epoch() {
        let run = Grant::Run {
            epoch: "demo".parse().unwrap(),
        };
        let adjudicate = Grant::Adjudicate {
            epoch: "demo".parse().unwrap(),
        };
        let label = Grant::Label {
            epoch: "demo".parse().unwrap(),
        };
        for (grant, keys) in [
            (Grant::Plan, &["exp", "scope", "sub"][..]),
            (Grant::Read, &["exp", "scope", "sub"][..]),
            (Grant::Operate, &["exp", "scope", "sub"][..]),
            (Grant::Admin, &["exp", "scope", "sub"][..]),
            (run, &["epoch", "exp", "scope", "sub"][..]),
            (adjudicate, &["epoch", "exp", "scope", "sub"][..]),
            (label, &["epoch", "exp", "scope", "sub"][..]),
        ] {
            let token = sign(&key(1), &Claims::new(&grant, "tester", 10)).unwrap();
            let body = token.split('.').nth(1).unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
            let sent: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
            assert_eq!(sent, keys, "{grant:?}");
            assert_eq!(verified(&key(1), &token).unwrap().grant().unwrap(), grant);
        }
    }

    /// Class H: a head or a body written as an array, though signed, is no token.
    #[test]
    fn a_token_written_as_arrays_does_not_verify() {
        use ed25519_dalek::Signer;
        let part = |text: &str| URL_SAFE_NO_PAD.encode(text);
        let head = part(r#"{"alg":"EdDSA","typ":"JWT"}"#);
        let body = part(r#"{"scope":"read","sub":"tester","exp":10}"#);
        for (head, body) in [
            (head.clone(), part(r#"["read",null,null,"tester",10]"#)),
            (part(r#"["EdDSA","JWT"]"#), body),
        ] {
            let signed = format!("{head}.{body}");
            let signature = key(7).sign(signed.as_bytes()).to_bytes();
            let token = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature));
            let refused = verified(&key(7), &token).err().unwrap_or_default();
            assert!(refused.contains("is an array"), "{signed}: {refused:?}");
        }
    }

    /// Review 7's R7-1: a validly signed token whose scope is written as a one-key object,
    /// the form serde reads as the unit variant it names, does not verify.
    #[test]
    fn a_token_with_a_word_written_as_an_object_does_not_verify() {
        use ed25519_dalek::Signer;
        let part = |text: &str| URL_SAFE_NO_PAD.encode(text);
        let signed = format!(
            "{}.{}",
            part(r#"{"alg":"EdDSA","typ":"JWT"}"#),
            part(r#"{"scope":{"read":null},"sub":"tester","exp":10}"#)
        );
        let signature = key(7).sign(signed.as_bytes()).to_bytes();
        let token = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature));
        let refused = verified(&key(7), &token).err().unwrap_or_default();
        assert!(
            refused.contains("$.scope is an object where a string belongs"),
            "{refused:?}"
        );
    }

    #[test]
    fn durations() {
        assert_eq!(seconds("30m"), Ok(1800));
        assert_eq!(seconds("-1h"), Ok(-3600));
        assert_eq!(seconds("2d"), Ok(172_800));
        assert!(seconds("30").is_err());
        assert!(seconds("m").is_err());
    }
}
