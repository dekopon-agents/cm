//! `cm api floor`, for cm's own CI: the least bump a release of the checked-out commit needs
//! over the newest `cm-X.Y.Z` tag, as the release loop reads it.

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::Ctx;
use crate::compat;
use crate::error::Error;
use crate::git;
use crate::run::Version;

pub(crate) const TAG: &str = "cm-";
const DOCUMENT: &str = "openapi/cm-api.json";
const MANIFEST: &str = "Cargo.toml";

/// Never a major: before 1.0 there is none, and from there on it is a person's call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Bump {
    Patch,
    Minor,
}

/// What a release holds that its version follows from.
struct Client {
    version: Version,
    document: Value,
}

impl Client {
    fn read(dir: &Path, at: &str) -> Result<Self, Error> {
        let show = |file: &str| git::git(dir, &["show", &format!("{at}:{file}")]);
        let bad = |file: &str, why: String| Error::Input(format!("{at}:{file}: {why}"));
        let manifest: toml::Table = show(MANIFEST)?
            .parse()
            .map_err(|e: toml::de::Error| bad(MANIFEST, e.to_string()))?;
        let version = manifest
            .get("package")
            .and_then(|package| package.get("version")?.as_str())
            .and_then(Version::parse)
            .ok_or_else(|| bad(MANIFEST, "no package version X.Y.Z".to_owned()))?;
        let document =
            serde_json::from_str(&show(DOCUMENT)?).map_err(|e| bad(DOCUMENT, e.to_string()))?;
        Ok(Self { version, document })
    }
}

/// A minor when the released client cannot read every answer an API serving `commit`'s
/// document can send, each reason a line, or when `commit` already says a minor above it.
fn floor(released: &Client, commit: &Client) -> (Bump, Vec<String>) {
    let mut why = compat::refusals(&released.document, &commit.document);
    if commit.version.minor_above(released.version) {
        why.push(format!(
            "{MANIFEST} says {}, a minor above {}",
            commit.version, released.version
        ));
    }
    let bump = if why.is_empty() {
        Bump::Patch
    } else {
        Bump::Minor
    };
    (bump, why)
}

/// Prints the floor of the commit checked out in `dir`, and why on standard error.
pub fn show(ctx: &Ctx, dir: &Path) -> Result<(), Error> {
    let refs = git::git(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname:strip=2)",
            "refs/tags/cm-*",
        ],
    )?;
    let (version, tag) = refs
        .lines()
        .filter_map(|tag| Some((Version::parse(tag.strip_prefix(TAG)?)?, tag)))
        .max()
        .ok_or_else(|| {
            Error::Input(format!(
                "{} has no tag {TAG}X.Y.Z to measure from: git fetch origin 'refs/tags/{TAG}*:refs/tags/{TAG}*'",
                dir.display()
            ))
        })?;
    let mut released = Client::read(dir, &format!("refs/tags/{tag}"))?;
    released.version = version;
    let (bump, why) = floor(&released, &Client::read(dir, "HEAD")?);
    for line in &why {
        eprintln!("cm api floor: since {tag}: {line}");
    }
    let file = serde_json::json!({ "bump": bump });
    ctx.show(&file, || file.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn client(version: &str, document: Value) -> Client {
        Client {
            version: Version::parse(version).unwrap(),
            document,
        }
    }

    fn document() -> Value {
        serde_json::from_str(crate::api::DOCUMENT).unwrap()
    }

    #[test]
    fn only_an_answer_the_released_client_cannot_read_or_a_minor_already_said_is_a_minor() {
        let released = client("0.4.2", document());
        let bump = |commit: &Client| floor(&released, commit).0;

        let mut info = document();
        info["info"] = json!({"title": "another", "version": "9.9.9"});
        assert_eq!(bump(&client("0.4.2", info.clone())), Bump::Patch);
        // `main` lags the newest release, or says its next patch.
        assert_eq!(bump(&client("0.3.0", info.clone())), Bump::Patch);
        assert_eq!(bump(&client("0.4.3", info.clone())), Bump::Patch);
        for said in ["0.5.0", "1.0.0"] {
            assert_eq!(bump(&client(said, info.clone())), Bump::Minor, "{said}");
        }

        let mut key = document();
        key["components"]["schemas"]["Health"]["properties"]["extra"] = json!({"type": "string"});
        assert_eq!(bump(&client("0.4.2", key)), Bump::Minor);

        let mut code = document();
        code["components"]["schemas"]["Problem_Plain"]["properties"]["code"]["enum"]
            .as_array_mut()
            .unwrap()
            .push(json!("a_new_refusal"));
        assert_eq!(bump(&client("0.4.2", code)), Bump::Minor);
    }

    #[test]
    fn a_document_with_less_than_the_released_one_is_a_patch() {
        // The released client reads every answer of an API that sends no more than it knows.
        let mut released = client("0.4.2", document());
        released.document["components"]["schemas"]["Health"]["properties"]["extra"] =
            json!({"type": "string"});
        assert_eq!(
            floor(&released, &client("0.4.2", document())).0,
            Bump::Patch
        );
    }
}
