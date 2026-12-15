//! Asks a container registry, for each package, whether a release's version is unused or
//! there, and whether a stranger can read the package.

use std::env::VarError;
use std::error::Error;
use std::fmt;

use reqwest::{Client, Response, Url, header};

/// The manifest types a read accepts: OCI indexes and manifests, images and charts alike.
const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

/// Whether the release's version should be in the registry yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Expect {
    /// Before pushing: the version is unused.
    Absent,
    /// After pushing: the version is there.
    Present,
}

/// The workflow's login to the registry. No `Debug`, so nothing can print the token.
pub struct Login {
    actor: String,
    token: String,
}

impl Login {
    /// Reads `GITHUB_ACTOR` and `GH_TOKEN`; an empty one counts as unset.
    pub fn from_env(var: impl Fn(&str) -> Result<String, VarError>) -> Result<Self, Vec<Invalid>> {
        let read = |name| match var(name) {
            Ok(value) if !value.is_empty() => Ok(value),
            Ok(_) | Err(VarError::NotPresent) => Err(Invalid::Unset(name)),
            // The value itself is dropped: it can be the token.
            Err(VarError::NotUnicode(_)) => Err(Invalid::NotUnicode(name)),
        };
        match (read("GITHUB_ACTOR"), read("GH_TOKEN")) {
            (Ok(actor), Ok(token)) => Ok(Self { actor, token }),
            (actor, token) => Err([actor.err(), token.err()].into_iter().flatten().collect()),
        }
    }
}

/// An argument or variable that can't be used, each named so all are fixed in one go.
#[derive(Debug, PartialEq, Eq)]
pub enum Invalid {
    Package(String),
    Tag { flag: &'static str, value: String },
    Registry(String),
    Unset(&'static str),
    NotUnicode(&'static str),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Package(value) => write!(
                f,
                "package {value:?} is not owner/name: lowercase letters, digits, '.', '_' and '-', \
                 each part starting and ending with a letter or digit"
            ),
            Self::Tag { flag, value } => write!(
                f,
                "{flag} {value:?} is not a tag: 1 to 128 letters, digits, '_', '.' and '-', \
                 not starting with '.' or '-'"
            ),
            Self::Registry(value) => write!(f, "--registry {value:?} is not an http or https URL"),
            Self::Unset(name) => write!(f, "{name} is not set"),
            Self::NotUnicode(name) => write!(f, "{name} is not valid Unicode"),
        }
    }
}

/// What to ask the registry.
#[derive(Debug)]
pub struct Check {
    registry: String,
    packages: Vec<String>,
    known_tag: String,
    version: String,
    expect: Expect,
}

impl Check {
    /// Checks every argument, so an empty version can't read as an unused one.
    pub fn new(
        registry: &str,
        packages: Vec<String>,
        known_tag: String,
        version: String,
        expect: Expect,
    ) -> Result<Self, Vec<Invalid>> {
        let mut invalid = Vec::new();
        if !Url::parse(registry).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
            invalid.push(Invalid::Registry(registry.to_owned()));
        }
        invalid.extend(
            packages
                .iter()
                .filter(|package| !is_package(package))
                .map(|package| Invalid::Package(package.clone())),
        );
        for (flag, value) in [("--known-tag", &known_tag), ("--version", &version)] {
            if !is_tag(value) {
                invalid.push(Invalid::Tag {
                    flag,
                    value: value.clone(),
                });
            }
        }
        if !invalid.is_empty() {
            return Err(invalid);
        }
        Ok(Self {
            registry: registry.trim_end_matches('/').to_owned(),
            packages,
            known_tag,
            version,
            expect,
        })
    }

    /// Asks about every package, one after another, and keeps each one's result.
    pub async fn run(&self, client: &Client, login: &Login) -> Vec<(String, Result<(), Failure>)> {
        let mut results = Vec::with_capacity(self.packages.len());
        for package in &self.packages {
            results.push((package.clone(), self.package(client, login, package).await));
        }
        results
    }

    /// What a package that passed showed.
    pub fn passed(&self) -> String {
        let (known, version) = (&self.known_tag, &self.version);
        match self.expect {
            Expect::Absent => format!(
                "{known} reads with the login, {version} is unused, and a stranger can't read {known}"
            ),
            Expect::Present => format!(
                "{known} and {version} read with the login, and a stranger can read neither"
            ),
        }
    }

    async fn package(&self, client: &Client, login: &Login, package: &str) -> Result<(), Failure> {
        let token = self
            .login_token(client, login, package)
            .await
            .map_err(Step::LoginToken.failed())?;

        let known = Step::LoginRead(self.known_tag.clone());
        match self
            .read(client, package, &self.known_tag, Some(&token))
            .await
        {
            Ok(200) => {}
            Ok(status) => return Err(known.failed()(Fault::Status(status))),
            Err(fault) => return Err(known.failed()(fault)),
        }

        let step = Step::LoginRead(self.version.clone());
        let read = self
            .read(client, package, &self.version, Some(&token))
            .await;
        match (self.expect, read) {
            (Expect::Absent, Ok(404)) | (Expect::Present, Ok(200)) => {}
            (Expect::Absent, Ok(200)) => return Err(step.failed()(Fault::AlreadyExists)),
            (Expect::Present, Ok(404)) => return Err(step.failed()(Fault::Missing)),
            (_, Ok(status)) => return Err(step.failed()(Fault::Status(status))),
            (_, Err(fault)) => return Err(step.failed()(fault)),
        }

        let stranger = self
            .stranger_token(client, package)
            .await
            .map_err(Step::StrangerToken.failed())?;
        let tags = match self.expect {
            Expect::Absent => vec![&self.known_tag],
            Expect::Present => vec![&self.known_tag, &self.version],
        };
        for tag in tags {
            let step = Step::StrangerRead(tag.clone());
            match self.read(client, package, tag, stranger.as_deref()).await {
                Ok(401 | 403 | 404) => {}
                Ok(200) => return Err(step.failed()(Fault::Public)),
                Ok(status) => return Err(step.failed()(Fault::Status(status))),
                Err(fault) => return Err(step.failed()(fault)),
            }
        }
        Ok(())
    }

    fn token_url(&self, package: &str) -> String {
        format!("{}/token?scope=repository:{package}:pull", self.registry)
    }

    async fn login_token(
        &self,
        client: &Client,
        login: &Login,
        package: &str,
    ) -> Result<String, Fault> {
        let response = client
            .get(self.token_url(package))
            .basic_auth(&login.actor, Some(&login.token))
            .send()
            .await
            .map_err(Fault::Unreachable)?;
        match response.status().as_u16() {
            200 => pull_token(response).await,
            status => Err(Fault::Status(status)),
        }
    }

    /// A stranger's pull token, or none when the registry refuses one: that counts as private.
    async fn stranger_token(
        &self,
        client: &Client,
        package: &str,
    ) -> Result<Option<String>, Fault> {
        let response = client
            .get(self.token_url(package))
            .send()
            .await
            .map_err(Fault::Unreachable)?;
        match response.status().as_u16() {
            200 => pull_token(response).await.map(Some),
            401 | 403 | 404 => Ok(None),
            status => Err(Fault::Status(status)),
        }
    }

    async fn read(
        &self,
        client: &Client,
        package: &str,
        tag: &str,
        token: Option<&str>,
    ) -> Result<u16, Fault> {
        let mut request = client
            .get(format!("{}/v2/{package}/manifests/{tag}", self.registry))
            .header(header::ACCEPT, ACCEPT);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(Fault::Unreachable)?;
        Ok(response.status().as_u16())
    }
}

/// The `token` of a pull token's answer. Nothing from the body reaches a message: a decoder's
/// own message can quote it, and the body can hold a token.
async fn pull_token(response: Response) -> Result<String, Fault> {
    let body = response.bytes().await.map_err(Fault::TokenUnread)?;
    let json: serde_json::Value = serde_json::from_slice(&body).map_err(Fault::TokenNotJson)?;
    match json.get("token").and_then(serde_json::Value::as_str) {
        None => Err(Fault::NoToken),
        Some(token) if token.trim().is_empty() => Err(Fault::BlankToken),
        Some(token) => Ok(token.to_owned()),
    }
}

/// Where in a package's check something went wrong.
#[derive(Debug)]
pub enum Step {
    LoginToken,
    LoginRead(String),
    StrangerToken,
    StrangerRead(String),
}

impl Step {
    fn failed(self) -> impl FnOnce(Fault) -> Failure {
        move |fault| Failure { step: self, fault }
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoginToken => f.write_str("pull token with the login"),
            Self::LoginRead(tag) => write!(f, "reading {tag} with the login"),
            Self::StrangerToken => f.write_str("pull token without a login"),
            Self::StrangerRead(tag) => write!(f, "reading {tag} without a login"),
        }
    }
}

/// What went wrong at a step.
#[derive(Debug)]
pub enum Fault {
    /// A status the step has no meaning for.
    Status(u16),
    /// The registry never answered: never read as absent or private.
    Unreachable(reqwest::Error),
    /// A pull token's answer was 200, but its body broke off.
    TokenUnread(reqwest::Error),
    /// A pull token's answer was 200, but not JSON.
    TokenNotJson(serde_json::Error),
    /// A pull token's answer was JSON without a string `token`.
    NoToken,
    /// A pull token's answer had an empty or blank `token`: no evidence of anything.
    BlankToken,
    AlreadyExists,
    Missing,
    Public,
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => write!(f, "status {status}"),
            Self::Unreachable(error) => write!(f, "could not reach the registry: {}", Chain(error)),
            Self::TokenUnread(error) => write!(
                f,
                "status 200, but the pull token's body broke off: {}",
                Chain(error)
            ),
            // The kind and place of the fault only: serde_json's message can quote the body.
            Self::TokenNotJson(error) => write!(
                f,
                "status 200 without a pull token: the body is not JSON ({:?} error at line {} column {})",
                error.classify(),
                error.line(),
                error.column()
            ),
            Self::NoToken => {
                f.write_str("status 200 without a pull token: no string `token` in its JSON")
            }
            Self::BlankToken => f.write_str("status 200 with a blank pull token"),
            Self::AlreadyExists => {
                f.write_str("status 200: already exists: cut the next patch version")
            }
            Self::Missing => f.write_str("status 404: the version is not there"),
            Self::Public => f.write_str("status 200: the package is public"),
        }
    }
}

/// A package's check that failed, and where.
#[derive(Debug)]
pub struct Failure {
    step: Step,
    fault: Fault,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.step, self.fault)
    }
}

/// An error with each of its causes, joined by ": ".
pub struct Chain<'a>(pub &'a (dyn Error + 'static));

impl fmt::Display for Chain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut cause = self.0.source();
        while let Some(error) = cause {
            write!(f, ": {error}")?;
            cause = error.source();
        }
        Ok(())
    }
}

/// `owner/name`, or a deeper path, each part as the OCI distribution spec names them.
fn is_package(value: &str) -> bool {
    let mut parts = value.split('/');
    let part = |part: &str| {
        part.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
            && part.starts_with(|c: char| c.is_ascii_alphanumeric())
            && part.ends_with(|c: char| c.is_ascii_alphanumeric())
    };
    value.contains('/') && parts.all(part)
}

/// A tag as the OCI distribution spec has it: `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`.
fn is_tag(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && !value.starts_with(['.', '-'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_are_owner_and_name() {
        for good in [
            "acme/widget",
            "acme/charts/widget",
            "acme-co/w.x_y-z",
            "a1/b2",
        ] {
            assert!(is_package(good), "{good}");
        }
        for bad in [
            "",
            "widget",
            "acme/",
            "/widget",
            "acme//widget",
            "Acme/widget",
            "acme/-w",
            "acme/w?x",
            "acme/w x",
        ] {
            assert!(!is_package(bad), "{bad}");
        }
    }

    #[test]
    fn tags_follow_the_distribution_spec() {
        for good in ["0.4.2", "latest", "v1.2.3-rc.1", "_x", &"a".repeat(128)] {
            assert!(is_tag(good), "{good}");
        }
        for bad in ["", ".x", "-x", "1/2", "1?2", "1 2", &"a".repeat(129)] {
            assert!(!is_tag(bad), "{bad}");
        }
    }

    #[test]
    fn a_login_is_both_variables_and_says_which_are_missing() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
                    .ok_or(VarError::NotPresent)
            }
        };
        let login =
            Login::from_env(env(&[("GITHUB_ACTOR", "octo"), ("GH_TOKEN", "s3cret")])).unwrap();
        assert_eq!(
            (login.actor.as_str(), login.token.as_str()),
            ("octo", "s3cret")
        );
        assert_eq!(
            Login::from_env(env(&[("GITHUB_ACTOR", ""), ("OTHER", "x")])).err(),
            Some(vec![
                Invalid::Unset("GITHUB_ACTOR"),
                Invalid::Unset("GH_TOKEN")
            ])
        );
        assert_eq!(
            Login::from_env(env(&[("GITHUB_ACTOR", "octo")])).err(),
            Some(vec![Invalid::Unset("GH_TOKEN")])
        );
        let not_unicode = |name: &str| match name {
            "GH_TOKEN" => Err(VarError::NotUnicode("s3cret\u{fffd}".into())),
            _ => Ok("octo".to_owned()),
        };
        assert_eq!(
            Login::from_env(not_unicode).err(),
            Some(vec![Invalid::NotUnicode("GH_TOKEN")])
        );
    }
}
