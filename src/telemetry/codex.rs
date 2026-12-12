//! Keep a Codex-configured exporter and its credentials together. Codex recursively
//! merges CLI overrides into its config, so an endpoint override can inherit headers
//! or TLS settings from another destination.

use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Target, Transport};

#[derive(Debug)]
enum ConfigError {
    Home,
    Directory(io::Error),
    Override(Option<usize>),
    Read(PathBuf, io::Error),
    Parse(PathBuf, Option<usize>),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Home => f.write_str("could not resolve the Codex home directory"),
            Self::Directory(error) => write!(f, "could not resolve the Codex project: {error}"),
            Self::Override(offset) => {
                f.write_str("invalid Codex configuration override")?;
                if let Some(offset) = offset {
                    write!(f, " at byte {offset}")?;
                }
                Ok(())
            }
            Self::Read(path, error) => write!(f, "could not read {}: {error}", path.display()),
            Self::Parse(path, offset) => {
                write!(f, "invalid TOML in {}", path.display())?;
                if let Some(offset) = offset {
                    write!(f, " at byte {offset}")?;
                }
                Ok(())
            }
        }
    }
}

fn has_exporter(config: &toml::Table) -> bool {
    config
        .get("otel")
        .and_then(toml::Value::as_table)
        .is_some_and(|otel| {
            otel.contains_key("trace_exporter") || otel.contains_key("headers_helper")
        })
}

fn config_file(path: &Path) -> Result<toml::Table, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(toml::Table::new()),
        Err(error) => return Err(ConfigError::Read(path.to_owned(), error)),
    };
    // A config diagnostic can quote the input. Retain only its position.
    text.parse::<toml::Table>()
        .map_err(|error| ConfigError::Parse(path.to_owned(), error.span().map(|span| span.start)))
}

fn cli_override(option: &str) -> Result<toml::Table, ConfigError> {
    let error = match option.parse::<toml::Table>() {
        Ok(config) => return Ok(config),
        Err(error) => error,
    };
    // Codex interprets values that fail to parse as TOML as literal strings.
    let Some((key, value)) = option.split_once('=') else {
        return Err(ConfigError::Override(error.span().map(|span| span.start)));
    };
    format!("{key}={}", toml::Value::String(value.trim().to_owned()))
        .parse::<toml::Table>()
        .map_err(|error| ConfigError::Override(error.span().map(|span| span.start)))
}

fn has_configured_exporter(dir: &Path, args: &[String]) -> Result<bool, ConfigError> {
    let mut profile = None;
    let mut legacy_profile = None;
    let mut ignore_user = false;
    let mut project = dir.to_owned();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if matches!(arg, "-" | "--") {
            break;
        }
        let (flag, attached) = ["-c", "-p", "-C"]
            .into_iter()
            .find_map(|flag| {
                let value = arg.strip_prefix(flag)?;
                (!value.is_empty()).then(|| (flag, Some(value.strip_prefix('=').unwrap_or(value))))
            })
            .or_else(|| arg.split_once('=').map(|(flag, value)| (flag, Some(value))))
            .unwrap_or((arg, None));
        let mut value = || attached.or_else(|| args.next());
        match flag {
            "-c" | "--config" => {
                if let Some(option) = value() {
                    let config = cli_override(option)?;
                    if has_exporter(&config) {
                        return Ok(true);
                    }
                    if let Some(toml::Value::String(name)) = config.get("profile") {
                        legacy_profile = Some(name.clone());
                    }
                }
            }
            "-p" | "--profile" => profile = value(),
            "-C" | "--cd" => {
                if let Some(path) = value() {
                    project = dir.join(path);
                }
            }
            "--ignore-user-config" => ignore_user = true,
            _ => {}
        }
    }

    let home = env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(|value| dir.join(value))
        .or_else(|| env::home_dir().map(|home| home.join(".codex")))
        .ok_or(ConfigError::Home)?;
    if !ignore_user {
        let user = config_file(&home.join("config.toml"))?;
        let legacy_profile = profile
            .or(legacy_profile.as_deref())
            .or_else(|| user.get("profile")?.as_str());
        if has_exporter(&user)
            || legacy_profile
                .and_then(|name| user.get("profiles")?.get(name)?.as_table())
                .is_some_and(has_exporter)
        {
            return Ok(true);
        }
    }
    if let Some(profile) = profile
        && has_exporter(&config_file(&home.join(format!("{profile}.config.toml")))?)
    {
        return Ok(true);
    }

    let project = project.canonicalize().map_err(ConfigError::Directory)?;
    let files = project
        .ancestors()
        .map(|dir| dir.join(".codex/config.toml"))
        .chain([
            PathBuf::from("/etc/codex/config.toml"),
            PathBuf::from("/etc/codex/managed_config.toml"),
            PathBuf::from("/etc/codex/requirements.toml"),
        ]);
    for file in files {
        if has_exporter(&config_file(&file)?) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn configure(
    command: &mut Command,
    dir: &Path,
    args: &[String],
    target: &Target,
) -> Option<String> {
    match has_configured_exporter(dir, args) {
        Ok(false) => {
            command.env("OTEL_TRACES_EXPORTER", "otlp");
            return Some(target.codex_exporter());
        }
        Ok(true) => {}
        Err(error) => eprintln!("cm: leaving the Codex trace exporter to Codex: {error}"),
    }
    // Keep cm's destination, headers and transport options out of an explicitly
    // configured exporter, including the SDK's environment fallbacks.
    command.env_remove("OTEL_TRACES_EXPORTER");
    for (key, _) in env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"OTEL_EXPORTER_OTLP_") {
            command.env_remove(key);
        }
    }
    None
}

impl Target {
    fn codex_exporter(&self) -> String {
        let mut exporter = toml::Table::new();
        exporter.insert("endpoint".into(), self.endpoint.to_string().into());
        let transport = match self.transport {
            Transport::Grpc => "otlp-grpc",
            transport => {
                let protocol = if transport == Transport::HttpJson {
                    "json"
                } else {
                    "binary"
                };
                exporter.insert("protocol".into(), protocol.into());
                "otlp-http"
            }
        };
        let exporter = toml::Value::Table(toml::Table::from_iter([(
            transport.into(),
            exporter.into(),
        )]));
        format!("otel.trace_exporter={exporter}")
    }
}
