//! The signing key, and the tokens minted from it. A token is a JWT signed with
//! Ed25519 carrying exactly the claims the API reads: `scopes`, `epoch` and `lane` where
//! the scope is bound to them, `sub` and `exp`. A token's text is never printed, never
//! an argument and never in an error.

use std::collections::BTreeSet;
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

mod templates;
pub use templates::{Selection, Templates};

/// Service files start with a character no lane ID can contain.
#[derive(Clone, Copy)]
pub enum Slot<'a> {
    Service(&'a str),
    Lane(&'a str),
}

impl<'a> From<&'a str> for Slot<'a> {
    fn from(name: &'a str) -> Self {
        Self::Service(name)
    }
}

impl<'a> From<&'a Id> for Slot<'a> {
    fn from(lane: &'a Id) -> Self {
        Self::Lane(lane.as_str())
    }
}

const WORKER: &str = "builder";
const SERVICES: &[(&str, &str)] = &[
    ("read", "reader"),
    ("run", "loop"),
    ("supervisor", "supervisor"),
    ("plan", "editor"),
    ("combinator", "combinator"),
    ("admin", "owner"),
    ("adjudicate", "adjudicator"),
    ("label", "judge"),
    ("operate", "operator"),
    ("admit", "quota:admit:epoch"),
];

pub fn help() -> String {
    format!(
        "Token commands make no API calls. With an authorized signing key, mint a reader
  cm --epoch demo token mint --key signing.pem --template reader --for 1h
With only the issued demo/@read.jwt, make one API read
  cm --epoch demo board

See cm token templates for service slots and default lists. Use --slot to put
a custom list in a service file. For a lane use --template {WORKER} --lane NAME."
    )
}

impl<'a> Slot<'a> {
    pub fn select(slot: Option<&'a str>, lane: Option<&'a Id>, first: &str) -> Result<Self, Error> {
        if let Some(lane) = lane {
            if slot.is_some() {
                return Err(Error::Input(
                    "--lane selects the lane file. Omit --slot".into(),
                ));
            }
            return Ok(Self::from(lane));
        }
        if slot.is_none() && first == WORKER {
            return Err(Error::Input("these scopes require --lane".into()));
        }
        let name = SERVICES
            .iter()
            .find(|(name, default)| slot.map_or(first == *default, |s| s == *name))
            .ok_or_else(|| {
                let names = SERVICES
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ");
                Error::Input(format!(
                    "give --slot ({names}) or --lane for a lane-bound list"
                ))
            })?;
        Ok(Self::Service(name.0))
    }

    pub fn named(name: &'a Id) -> Self {
        if SERVICES.iter().any(|(s, _)| *s == name.as_str()) {
            Self::Service(name.as_str())
        } else {
            Self::from(name)
        }
    }

    pub fn name(self) -> &'a str {
        match self {
            Self::Service(name) | Self::Lane(name) => name,
        }
    }

    /// The runner counts starts by actor, including starts on a lane called run.
    pub fn subject(self) -> &'a str {
        match self {
            Self::Lane("run") => "lane-run",
            _ => self.name(),
        }
    }

    fn file(self) -> String {
        match self {
            Self::Service(name) => format!("@{name}.jwt"),
            Self::Lane(name) => format!("{name}.jwt"),
        }
    }

    fn lane(self) -> Option<&'a str> {
        match self {
            Self::Service(_) => None,
            Self::Lane(name) => Some(name),
        }
    }

    pub fn default_list(self) -> Result<Vec<String>, Error> {
        let name = match self {
            Self::Lane(_) => WORKER,
            Self::Service(name) => SERVICES
                .iter()
                .find(|(s, _)| *s == name)
                .map(|(_, t)| *t)
                .ok_or_else(|| Error::Input(format!("unknown service slot {name}")))?,
        };
        Templates::defaults()?.list(name)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claims {
    scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lane: Option<String>,
    sub: String,
    exp: u64,
}

impl Claims {
    fn new(
        scopes: Vec<String>,
        epoch: &Id,
        lane: Option<&str>,
        sub: &str,
        exp: u64,
    ) -> Result<Self, Error> {
        let (bound, needs_lane) = Templates::defaults()?.bindings(&scopes)?;
        if needs_lane != lane.is_some() {
            return Err(Error::Input(
                if needs_lane {
                    "these scopes require --lane"
                } else {
                    "these scopes do not take --lane"
                }
                .into(),
            ));
        }
        if sub.trim().is_empty() {
            return Err(Error::Input("give a nonempty --sub".into()));
        }
        Ok(Self {
            scopes,
            epoch: bound.then(|| epoch.to_string()),
            lane: lane.map(str::to_owned),
            sub: sub.into(),
            exp,
        })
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
    pub fn read<'a>(epoch: &Id, name: impl Into<Slot<'a>>) -> Result<Self, Error> {
        let path = folder(epoch)?.join(name.into().file());
        let secret = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        // A consumer checks the format without a key. Only the API authorizes the call.
        parse(secret.trim()).map_err(|why| {
            Error::Input(format!(
                "{}: {why}. Ask the issuer to remint with cm token mint",
                path.display()
            ))
        })?;
        Ok(Self {
            secret: secret.trim().to_owned(),
            path,
        })
    }

    /// One detached reader's run request, without another token file.
    pub(crate) fn short(
        key: &Path,
        epoch: &Id,
        lane: Option<&str>,
        sub: &str,
        action: &str,
    ) -> Result<Self, Error> {
        let claims = Claims::new(
            Templates::defaults()?.list(action)?,
            epoch,
            lane,
            sub,
            ends(now(), 300)?,
        )?;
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
            && entry.path().join(Slot::Service("read").file()).is_file()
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

/// Parse the wire format only. Never renew from these claims without verification.
fn parse(token: &str) -> Result<(Claims, Signature, &str), String> {
    let mut parts = token.split('.');
    let (Some(head), Some(body), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("not a compact JWT".to_owned());
    };
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|e| e.to_string());
    let head: Head = crate::strict::from_slice(&decode(head)?).map_err(|e| e.to_string())?;
    if head.alg != "EdDSA" || head.typ != "JWT" {
        return Err("expected an EdDSA JWT".into());
    }
    let signed = &token[..token.len() - signature.len() - 1];
    let signature = Signature::from_slice(&decode(signature)?).map_err(|e| e.to_string())?;
    let bytes = decode(body)?;
    let claims: Claims = crate::strict::from_slice(&bytes).map_err(|e| e.to_string())?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    for key in ["epoch", "lane"] {
        if value.get(key).is_some_and(|v| v.is_null()) {
            return Err(format!("null {key} binding"));
        }
    }
    if claims.sub.trim().is_empty() || claims.exp == 0 {
        return Err("empty subject or expiry".into());
    }
    // A detached worker can outlive its issuer. Only signing and renewal need
    // this binary's registry. The API checks the permissions of issued grants.
    templates::check_list(&claims.scopes).map_err(|why| why.to_string())?;
    Ok((claims, signature, signed))
}

/// The claims of a token `key` signed, including a token past expiry.
fn verified(key: &SigningKey, token: &str) -> Result<Claims, String> {
    let (claims, signature, signed) = parse(token)?;
    key.verifying_key()
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| "not signed by this key".to_owned())?;
    let (epoch, lane) = Templates::defaults()
        .and_then(|lists| lists.bindings(&claims.scopes))
        .map_err(|why| why.to_string())?;
    for (name, required, value) in [
        ("epoch", epoch, &claims.epoch),
        ("lane", lane, &claims.lane),
    ] {
        match (required, value) {
            (true, Some(id)) => {
                id.parse::<Id>()?;
            }
            (true, None) => return Err(format!("missing {name} binding")),
            (false, Some(_)) => return Err(format!("unexpected {name} binding")),
            (false, None) => {}
        }
    }
    Ok(claims)
}

/// Serialize local mint and renewal across the read, verification and atomic rename.
fn lock(dir: &Path) -> Result<std::fs::File, Error> {
    let file = std::fs::File::open(dir).map_err(|e| Error::io(dir, e))?;
    file.lock().map_err(|e| Error::io(dir, e))?;
    Ok(file)
}

pub fn mint_in(
    root: &Path,
    key: &SigningKey,
    epoch: &Id,
    slot: Slot<'_>,
    scopes: Vec<String>,
    sub: &str,
    by: i64,
) -> Result<PathBuf, Error> {
    let claims = Claims::new(scopes, epoch, slot.lane(), sub, ends(now(), by)?)?;
    let token = sign(key, &claims)?;
    let dir = root.join(epoch.as_str());
    make_folder(&dir)?;
    let path = dir.join(slot.file());
    let _lock = lock(&dir)?;
    put(&path, token.as_bytes())?;
    Ok(path)
}

pub const WINDOW: i64 = 6 * 3600;

pub struct Renewal {
    pub files: Vec<PathBuf>,
    pub warnings: BTreeSet<String>,
}

/// Only the loop creates missing files, and only for eligible lanes.
pub fn renew(
    key: &SigningKey,
    epoch: &Id,
    rows: &[crate::api::types::LaneRow],
    create: bool,
    within: i64,
) -> Result<Renewal, Error> {
    if !(0..=WINDOW).contains(&within) {
        return Err(Error::Input("use --within between 0s and 6h".into()));
    }
    let dir = folder(epoch)?;
    let now = now();
    renew_at(&dir, key, epoch, rows, create, ends(now, within)?, now)
}

fn renew_at(
    dir: &Path,
    key: &SigningKey,
    epoch: &Id,
    rows: &[crate::api::types::LaneRow],
    create: bool,
    due: u64,
    now: u64,
) -> Result<Renewal, Error> {
    use crate::api::types::LaneRow;
    use crate::id::same;
    let mut managed = vec![
        Slot::Service("read"),
        Slot::Service("run"),
        Slot::Service("supervisor"),
    ];
    let mut excluded = BTreeSet::from([crate::lanes::DISPUTES, "mac", "admin"].map(String::from));
    for row in rows {
        if let LaneRow::PersonLane(row) = row {
            excluded.insert(row.lane.name.to_ascii_lowercase());
        }
    }
    for row in rows {
        let name = match row {
            LaneRow::ModelLane(r) => r.lane.name.as_str(),
            LaneRow::ScriptLane(r) if same(&r.lane.name, crate::run::SHIP) => crate::run::SHIP,
            _ => continue,
        };
        if !excluded.contains(&name.to_ascii_lowercase()) {
            name.parse::<Id>().map_err(Error::Input)?;
            managed.push(Slot::Lane(name));
        }
    }
    let _lock = lock(dir)?;
    let exp = ends(now, RENEWED)?;
    let mut warnings = BTreeSet::new();
    let mut writes = Vec::new();
    for slot in managed {
        let path = dir.join(slot.file());
        let scopes = slot.default_list()?;
        let claims = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if create && slot.lane().is_some() {
                    let claims = Claims::new(scopes, epoch, slot.lane(), slot.subject(), exp)?;
                    writes.push((path, claims, false));
                }
                continue;
            }
            Err(e) => Err(e.to_string()),
            Ok(text) => verified(key, text.trim()),
        };
        let mut claims = match claims {
            Ok(claims) => claims,
            Err(why) => {
                warnings.insert(format!(
                    "{}: {why}. Not renewing slot {}. Remint with cm token mint before expiry",
                    path.display(),
                    slot.name()
                ));
                continue;
            }
        };
        let expected = Claims::new(scopes, epoch, slot.lane(), &claims.sub, exp)?;
        if claims.scopes != expected.scopes
            || claims.lane != expected.lane
            || claims.epoch != expected.epoch
        {
            let missing: Vec<_> = expected
                .scopes
                .iter()
                .filter(|s| !claims.scopes.contains(s))
                .collect();
            let extra: Vec<_> = claims
                .scopes
                .iter()
                .filter(|s| !expected.scopes.contains(s))
                .collect();
            warnings.insert(format!(
                "{} expires at {}. Not renewing slot {}. Missing {missing:?}, extra {extra:?}, bindings {:?}/{:?} expected {:?}/{:?}. Remint with cm token mint before expiry",
                path.display(),
                claims.exp,
                slot.name(),
                claims.epoch,
                claims.lane,
                expected.epoch,
                expected.lane
            ));
            continue;
        }
        if claims.exp <= due {
            claims.exp = exp;
            writes.push((path, claims, true));
        }
    }
    let mut renewed = Vec::new();
    for (path, claims, existing) in writes {
        put(&path, sign(key, &claims)?.as_bytes())?;
        if existing {
            tracing::info!(lane = claims.lane.as_deref(), file = %path.display(), expires_at = exp, "token renewed");
            renewed.push(path);
        } else {
            tracing::info!(lane = claims.lane.as_deref(), file = %path.display(), expires_at = exp, "work token minted");
        }
    }
    renewed.sort();
    Ok(Renewal {
        files: renewed,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn key(byte: u8) -> SigningKey {
        SigningKey::from_bytes(&[byte; 32])
    }

    #[test]
    fn a_minted_token_verifies_with_the_public_key_and_carries_the_claims() {
        let grant = Slot::Lane("lane-a").default_list().unwrap();
        let token = sign(
            &key(7),
            &Claims::new(
                grant.clone(),
                &"demo".parse().unwrap(),
                Some("lane-a"),
                "tester",
                4_000_000_000,
            )
            .unwrap(),
        )
        .unwrap();
        let claims = verified(&key(7), &token).unwrap();
        assert_eq!(claims.scopes, grant);
        assert_eq!((claims.sub.as_str(), claims.exp), ("tester", 4_000_000_000));
        let body = token.split('.').nth(1).unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
        let keys: Vec<_> = body.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["epoch", "exp", "lane", "scopes", "sub"]);
        let head = token.split('.').next().unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.decode(head).unwrap(),
            br#"{"alg":"EdDSA","typ":"JWT"}"#
        );
    }

    #[test]
    fn a_token_from_another_key_or_tampered_does_not_verify() {
        let token = sign(
            &key(7),
            &Claims::new(
                Slot::Service("read").default_list().unwrap(),
                &"demo".parse().unwrap(),
                None,
                "tester",
                10,
            )
            .unwrap(),
        )
        .unwrap();
        assert!(verified(&key(8), &token).is_err());
        let mut parts: Vec<String> = token.split('.').map(str::to_owned).collect();
        parts[1] = URL_SAFE_NO_PAD.encode(br#"{"scope":"admin","sub":"tester","exp":10}"#);
        assert!(verified(&key(7), &parts.join(".")).is_err());
    }

    #[test]
    fn managed_grants_renew_at_six_hours_without_changing_their_actor_or_list() {
        let dir = tempfile::tempdir().unwrap();
        let epoch = "demo".parse().unwrap();
        let now = 100000;
        let key = key(8);
        let write = |name: &str, list: &str, exp| {
            let path = dir.path().join(Slot::Service(name).file());
            let claims = Claims::new(
                Templates::defaults().unwrap().list(list).unwrap(),
                &epoch,
                None,
                "fixture",
                exp,
            )
            .unwrap();
            put(&path, sign(&key, &claims).unwrap().as_bytes()).unwrap();
            path
        };
        let due = now + 21600;
        let read = write("read", "reader", due);
        let run = write("run", "loop", due + 1);
        let supervisor = write("supervisor", "supervisor", now - 1);
        let renew = || renew_at(dir.path(), &key, &epoch, &[], false, due, now).unwrap();
        assert_eq!(renew().files, [read.clone(), supervisor]);
        let claims = |p: &Path| verified(&key, &std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(claims(&read).exp, now + 86400);
        assert_eq!(claims(&read).sub, "fixture");
        assert_eq!(
            claims(&read).scopes,
            Slot::Service("read").default_list().unwrap()
        );
        assert_eq!(claims(&run).exp, due + 1);
        let privileged = write("admin", "owner", now);
        std::fs::rename(privileged, &read).unwrap();
        write("run", "quota:admit:epoch", now);
        let result = renew();
        assert!(result.files.is_empty());
        assert_eq!(result.warnings.len(), 2);
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("slot run") && w.contains("demand:read:epoch"))
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("slot read") && w.contains("card:force:all"))
        );
        assert_eq!(claims(&read).exp, now);
        assert_eq!(claims(&run).exp, now);
    }

    #[test]
    fn removed_scopes_and_invalid_signatures_leave_other_slots_renewable() {
        let dir = tempfile::tempdir().unwrap();
        let epoch = "demo".parse().unwrap();
        for name in ["read", "run", "supervisor"] {
            let slot = Slot::Service(name);
            let mut claims =
                Claims::new(slot.default_list().unwrap(), &epoch, None, name, 100).unwrap();
            if name == "read" {
                claims.scopes.push("z:removed:all".into());
            }
            let signer = if name == "supervisor" { key(2) } else { key(1) };
            put(
                &dir.path().join(slot.file()),
                sign(&signer, &claims).unwrap().as_bytes(),
            )
            .unwrap();
        }
        let result = renew_at(dir.path(), &key(1), &epoch, &[], false, 100, 100).unwrap();
        assert_eq!(result.files, [dir.path().join("@run.jwt")]);
        assert_eq!(result.warnings.len(), 2);
        for (slot, why) in [
            ("slot read", "z:removed:all"),
            ("slot supervisor", "not signed by this key"),
        ] {
            assert!(
                result
                    .warnings
                    .iter()
                    .any(|w| w.contains(slot) && w.contains(why) && w.contains("cm token mint"))
            );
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
            (
                head.clone(),
                part(r#"[["board:read:all"],null,null,"tester",10]"#),
            ),
            (part(r#"["EdDSA","JWT"]"#), body),
        ] {
            let signed = format!("{head}.{body}");
            let signature = key(7).sign(signed.as_bytes()).to_bytes();
            let token = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature));
            let refused = verified(&key(7), &token).err().unwrap_or_default();
            assert!(refused.contains("is an array"), "{refused:?}");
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
            part(r#"{"scopes":[{"read":null}],"sub":"tester","exp":10}"#)
        );
        let signature = key(7).sign(signed.as_bytes()).to_bytes();
        let token = format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature));
        let refused = verified(&key(7), &token).err().unwrap_or_default();
        assert!(refused.contains("expected a string"), "{refused:?}");
    }

    #[test]
    fn legacy_mixed_unknown_and_misbound_signed_claims_are_refused() {
        use serde_json::json;
        let key = key(9);
        let head = encode(&json!({"alg":"EdDSA","typ":"JWT"})).unwrap();
        for (mut body, why) in [
            (json!({"scope":"read"}), "unknown field"),
            (
                json!({"scope":"read","scopes":["board:read:all"]}),
                "unknown field",
            ),
            (
                json!({"kind":"read","scopes":["board:read:all"]}),
                "unknown field",
            ),
            (json!({"scopes":[]}), "nonempty"),
            (json!({"scopes":["bogus"]}), "unknown scope"),
            (json!({"scopes":["mcp:use","mcp:use"]}), "unique"),
            (json!({"scopes":["mcp:use","board:read:all"]}), "sorted"),
            (
                json!({"scopes":["board:read:all"],"epoch":null}),
                "null epoch",
            ),
            (
                json!({"scopes":["board:read:all"],"epoch":"demo"}),
                "unexpected epoch",
            ),
            (json!({"scopes":["demand:read:epoch"]}), "missing epoch"),
            (
                json!({"scopes":["work:claim:lane"],"epoch":"demo"}),
                "missing lane",
            ),
        ] {
            body["sub"] = json!("sky");
            body["exp"] = json!(1000);
            let signed = format!("{head}.{}", encode(&body).unwrap());
            let token = format!(
                "{signed}.{}",
                URL_SAFE_NO_PAD.encode(key.sign(signed.as_bytes()).to_bytes())
            );
            let error = verified(&key, &token).unwrap_err();
            assert!(error.contains(why) && !error.contains(&token), "{error}");
        }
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
