//! `cm upgrade [<version>]`: fetches that release's archive for this platform, checks
//! it against the release's `.sha256` file, and puts its `cm` in place of this one with
//! one rename. With no version, the API's health route names the oldest `cm` it takes.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::run::Version;

/// Where releases are downloaded from, `CM_RELEASES` if set.
const RELEASES: &str = "https://github.com/dekopon-agents/cm/releases/download";

/// The release target this binary runs on, as the release workflow names its archives.
pub fn target() -> Result<&'static str, Error> {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => Ok("aarch64-apple-darwin"),
        ("x86_64", "linux") => Ok("x86_64-unknown-linux-musl"),
        ("aarch64", "linux") => Ok("aarch64-unknown-linux-musl"),
        (arch, os) => Err(Error::Input(format!(
            "no cm release is built for {arch} {os}"
        ))),
    }
}

/// `major.minor.patch`, each a number.
pub fn version(text: &str) -> Result<String, Error> {
    match Version::parse(text) {
        Some(_) => Ok(text.to_owned()),
        None => Err(Error::Input(format!(
            "{text:?} is not a version: major.minor.patch"
        ))),
    }
}

/// All `cm upgrade` reads of the API's health. The check of an answer against the document,
/// which every other read keeps, would stop the old cm that needs the upgrade at the first
/// key added since it was built.
#[derive(serde::Deserialize)]
struct Oldest {
    min_client: String,
}

async fn fetch(http: &reqwest::Client, url: &str) -> Result<Vec<u8>, Error> {
    let answer = http
        .get(url)
        .send()
        .await
        .map_err(|e| Error::Unreachable(format!("{url}: {e}")))?;
    if !answer.status().is_success() {
        return Err(Error::Input(format!("{url}: status {}", answer.status())));
    }
    let bytes = answer
        .bytes()
        .await
        .map_err(|e| Error::Unreachable(format!("{url}: {e}")))?;
    Ok(bytes.to_vec())
}

/// The `cm` inside a release archive, `cm-<version>-<target>/cm`.
fn unpack(archive: &[u8], top: &str) -> Result<Vec<u8>, Error> {
    let bad = |why: String| Error::Input(format!("the archive: {why}"));
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    let wanted = Path::new(top).join("cm");
    for entry in tar.entries().map_err(|e| bad(e.to_string()))? {
        let mut entry = entry.map_err(|e| bad(e.to_string()))?;
        if entry.path().map_err(|e| bad(e.to_string()))? == wanted {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .map_err(|e| bad(e.to_string()))?;
            return Ok(bytes);
        }
    }
    Err(bad(format!("no {}", wanted.display())))
}

/// Replaces `binary` with `bytes`: written beside it, made executable, then renamed
/// over it, so the old binary stays until the new one is whole.
fn replace(binary: &Path, bytes: &[u8], version: &str) -> Result<(), Error> {
    let side = binary.with_file_name(format!(".cm-{version}.part"));
    std::fs::write(&side, bytes).map_err(|e| Error::io(&side, e))?;
    std::fs::set_permissions(&side, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| Error::io(&side, e))?;
    std::fs::rename(&side, binary).map_err(|e| Error::io(binary, e))
}

/// Downloads, checks and installs `version`, or the oldest the API accepts. Returns
/// the version and the binary it replaced.
pub async fn upgrade(version: Option<String>) -> Result<(String, PathBuf), Error> {
    let version = match version {
        Some(v) => self::version(&v)?,
        None => {
            const OPERATION: &str = "GET /health";
            let body = crate::api::raw(OPERATION, "/health").await?;
            let oldest: Oldest = serde_json::from_slice(&body).map_err(|e| Error::BadReply {
                operation: OPERATION,
                why: e.to_string(),
            })?;
            self::version(&oldest.min_client)?
        }
    };
    let releases = std::env::var("CM_RELEASES").unwrap_or_else(|_| RELEASES.to_owned());
    let top = format!("cm-{version}-{}", target()?);
    let name = format!("{top}.tar.gz");
    let url = format!("{}/cm-{version}/{name}", releases.trim_end_matches('/'));
    let http = reqwest::Client::builder()
        .no_gzip()
        .user_agent(concat!("cm/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| Error::Unreachable(e.to_string()))?;
    let archive = fetch(&http, &url).await?;
    let listed = fetch(&http, &format!("{url}.sha256")).await?;
    let listed = String::from_utf8_lossy(&listed);
    let mut fields = listed.split_whitespace();
    let (sum, file) = (
        fields.next(),
        fields.next().map(|f| f.trim_start_matches('*')),
    );
    if file != Some(name.as_str()) {
        return Err(Error::Input(format!("{name}.sha256 does not name {name}")));
    }
    let actual = crate::git::sha256(&archive);
    if sum != Some(actual.as_str()) {
        return Err(Error::Input(format!(
            "{name} does not match its sha256 file: this cm is left in place"
        )));
    }
    let bytes = unpack(&archive, &top)?;
    let binary =
        std::env::current_exe().map_err(|e| Error::Input(format!("this cm's path: {e}")))?;
    replace(&binary, &bytes, &version)?;
    Ok((version, binary))
}

#[cfg(test)]
mod tests {
    use super::version;

    #[test]
    fn a_version_is_three_numbers() {
        assert!(version("0.20.1").is_ok());
        assert_eq!(version("0.020.1").unwrap(), "0.020.1");
        for bad in [
            "0.20",
            "v0.20.1",
            "0.20.1-rc",
            "0..1",
            "a.b.c",
            "1.2.3.4",
            "",
            "0.+1.0",
            " 0.20.1",
            "18446744073709551616.0.0",
        ] {
            assert_eq!(
                version(bad).unwrap_err().to_string(),
                format!("{bad:?} is not a version: major.minor.patch")
            );
        }
    }
}
