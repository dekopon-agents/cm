//! Generates the HTTP client from the vendored OpenAPI document, so a route `cm` and the
//! API disagree on does not compile.
//!
//! progenitor takes one success type and one error type per operation, and counts a
//! `default` response as both. Every operation in the document answers `200` with its
//! type and `default` with `Problem`, so `default` is read as `4XX` and `5XX` here: the
//! same responses, in the form progenitor takes.

// Build scripts cannot use the application process runner in src/spawn.rs.
#![allow(clippy::disallowed_methods)]

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use serde_json::Value;

const DOCUMENT: &str = "openapi/cm-api.json";

#[derive(Debug)]
enum GitError {
    Io(io::Error),
    Failed { status: ExitStatus, stderr: String },
    Utf8(std::string::FromUtf8Error),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Failed { status, stderr } => write!(f, "git exited with {status}: {stderr}"),
            Self::Utf8(error) => error.fmt(f),
        }
    }
}

fn git(args: &[&str]) -> Result<String, GitError> {
    let output = Command::new("git")
        .arg("--git-dir=.git")
        .env_remove("GIT_COMMON_DIR")
        .args(args)
        .output()
        .map_err(GitError::Io)?;
    if !output.status.success() {
        return Err(GitError::Failed {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr)
                .trim()
                .replace('\n', " "),
        });
    }
    let mut stdout = String::from_utf8(output.stdout).map_err(GitError::Utf8)?;
    if stdout.ends_with('\n') {
        stdout.pop();
    }
    Ok(stdout)
}

fn watch(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
}

fn watch_if_present(path: &Path) -> Result<bool, GitError> {
    let present = path.try_exists().map_err(GitError::Io)?;
    if present {
        watch(path);
    }
    Ok(present)
}

fn build_commit() -> Result<Option<String>, GitError> {
    // Cargo runs this in the crate root. Without its own Git metadata, a source
    // copy has no commit, even if the directory is inside another checkout.
    let marker = Path::new(".git");
    match marker.metadata() {
        Ok(metadata) if metadata.is_file() => watch(marker),
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(GitError::Io(error)),
    }

    watch(Path::new(&git(&["rev-parse", "--git-path", "HEAD"])?));
    let packed = git(&["rev-parse", "--git-path", "packed-refs"])?;
    watch_if_present(Path::new(&packed))?;

    let common = PathBuf::from(git(&["rev-parse", "--git-common-dir"])?);
    let tables = common.join("reftable/tables.list");
    if watch_if_present(&tables)? {
        // Reftable stores shared branches in the common directory and a
        // linked worktree's HEAD in its own table.
        let local = git(&["rev-parse", "--git-path", "reftable/tables.list"])?;
        if Path::new(&local) != tables {
            watch_if_present(Path::new(&local))?;
        }
    } else {
        match git(&["symbolic-ref", "--quiet", "HEAD"]) {
            Ok(branch) => {
                let loose = git(&["rev-parse", "--git-path", &branch])?;
                // A packed or unborn branch can gain a loose ref. Watch its
                // nearest existing parent, since a missing path is always dirty.
                for path in Path::new(&loose).ancestors() {
                    if watch_if_present(path)? {
                        break;
                    }
                }
            }
            Err(GitError::Failed { status, .. }) if status.code() == Some(1) => {}
            Err(error) => return Err(error),
        }
    }

    git(&["rev-parse", "--verify", "HEAD^{commit}"]).map(Some)
}

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed={DOCUMENT}");
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    let revision = match build_commit() {
        Ok(Some(commit)) => format!("commit {commit}"),
        unavailable => {
            if let Err(error) = unavailable {
                println!("cargo:warning=could not determine the build commit: {error}");
            }
            // Git can recover without any file changing. Cargo retries a missing
            // path on every build, so deliberately never create this file.
            watch(&out.join("retry-git"));
            "no commit".to_owned()
        }
    };
    println!("cargo:rustc-env=CM_BUILD_REVISION={revision}");
    let mut document: Value = serde_json::from_str(&std::fs::read_to_string(DOCUMENT)?)?;
    // The reader must refresh against APIs without facts until the loop reports them.
    document["paths"]
        .as_object_mut()
        .ok_or("no paths")?
        .remove("/v1/epochs/{epoch}/facts");
    std::fs::write(out.join("cm-api.json"), serde_json::to_vec(&document)?)?;

    // Progenitor omits empty inline maps on serialization. Name them so
    // strict read-back keeps Some({}) distinct from None.
    let schemas = &mut document["components"]["schemas"];
    for (schema, field, name) in [
        ("LaneDemand", "outside", "OutsideByCard"),
        ("EventView_ClaimEvent", "readings", "ClaimReadings"),
    ] {
        schemas[name] = std::mem::replace(
            &mut schemas[schema]["properties"][field],
            serde_json::json!({"$ref": format!("#/components/schemas/{name}")}),
        );
    }
    let paths = document["paths"].as_object_mut().ok_or("no paths")?;
    for operation in paths.values_mut().filter_map(Value::as_object_mut) {
        for operation in operation.values_mut() {
            let responses = operation["responses"]
                .as_object_mut()
                .ok_or("no responses")?;
            let problem = responses
                .remove("default")
                .ok_or("an operation has no default")?;
            responses.insert("4XX".to_owned(), problem.clone());
            responses.insert("5XX".to_owned(), problem);
        }
    }
    let spec: openapiv3::OpenAPI = serde_json::from_value(document)?;
    // Log route templates from the spec, never URLs containing request parameters.
    let mut routes =
        String::from("fn route(operation: &str) -> &'static str { match operation {\n");
    for (path, _, operation) in spec.operations() {
        if let Some(id) = &operation.operation_id {
            use std::fmt::Write;
            writeln!(routes, "{id:?} => {path:?},")?;
        }
    }
    routes.push_str("_ => \"unknown\", } }\n");
    let mut settings = progenitor::GenerationSettings::default();
    settings.with_interface(progenitor::InterfaceStyle::Positional);
    for name in ["RecipeKind", "MoveWord", "VerdictWord", "MaturityWord"] {
        settings.with_patch(
            name,
            progenitor::TypePatch::default().with_derive("clap::ValueEnum"),
        );
    }
    // The loop sends what it says again only when it differs from what it last said.
    for name in ["LoopBody", "LoopRelease", "MachineWait"] {
        settings.with_patch(
            name,
            progenitor::TypePatch::default().with_derive("PartialEq"),
        );
    }
    let generator = progenitor::Generator::build(&settings, &spec)?;
    let code = prettyplease::unparse(&syn::parse2(generator.generate_sdk().into_stream())?);
    std::fs::write(out.join("api.rs"), code)?;
    std::fs::write(out.join("routes.rs"), routes)?;
    Ok(())
}
