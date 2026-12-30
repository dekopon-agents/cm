//! Connectors: one scoped secret each for a hosted client, made, revoked and listed with
//! an admin token. The secret the API hands back once goes into
//! `<token folder>/connectors/<name>.secret`, mode 0600 in a 0700 folder, and as
//! `src/tokens.rs` has it for a token, it is never printed, never an argument and never in
//! an error.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::api::{self, types};
use crate::error::Error;
use crate::id::{self, Id};
use crate::plan::{call, with};
use crate::{Ctx, tokens};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Make a connector good for the duration from now, and write its secret into
    /// <folder>/connectors/<name>.secret, mode 0600; refused before any request when that
    /// file exists. Prints the file, the name and when it ends, never the secret (admin).
    Add {
        name: Id,
        /// How long its secret is taken, such as 30d or 365d.
        #[arg(long = "for", value_parser = lifetime)]
        good_for: i64,
        /// Combine chat scopes or templates. Use chat_control explicitly for control.
        #[arg(long = "template", default_value = "chat")]
        choices: Vec<String>,
        /// Local TOML [templates] definitions.
        #[arg(long)]
        templates: Option<PathBuf>,
    },
    /// Revoke a connector, then delete its secret file if there is one (admin).
    Revoke {
        name: Id,
        #[arg(long)]
        reason: String,
    },
    /// Every connector: when it was made, when it ends and its revocation (admin).
    List,
}

pub async fn run(ctx: &Ctx, command: Command) -> Result<(), Error> {
    match command {
        Command::Add {
            name,
            good_for,
            choices,
            templates,
        } => {
            add(
                ctx,
                &name,
                good_for,
                tokens::Selection { choices, templates }.resolve()?,
            )
            .await
        }
        Command::Revoke { name, reason } => revoke(ctx, &name, reason).await,
        Command::List => list(ctx).await,
    }
}

fn folder() -> Result<PathBuf, Error> {
    Ok(tokens::root()?.join("connectors"))
}

/// Where a connector's secret is kept. `name` is an [`Id`] or the API's spelling of one.
fn secret_file(name: &str) -> Result<PathBuf, Error> {
    Ok(folder()?.join(format!("{name}.secret")))
}

/// A duration for `--for`: as `cm token mint` reads one, and more than none, since a
/// connector already ended is no use.
fn lifetime(text: &str) -> Result<i64, String> {
    match tokens::seconds(text)? {
        by if by > 0 => Ok(by),
        _ => Err(format!("{text:?} is not a length of time after now")),
    }
}

async fn add(ctx: &Ctx, name: &Id, good_for: i64, scopes: Vec<String>) -> Result<(), Error> {
    let path = secret_file(name.as_str())?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return Err(Error::SecretExists(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(&path, e)),
    }
    let ends = tokens::ends(tokens::now(), good_for)?;
    let admin = with(ctx.epoch()?, "admin")?;
    let folder = folder()?;
    tokens::make_folder(&folder)?;
    std::fs::set_permissions(&folder, Permissions::from_mode(0o700))
        .map_err(|e| Error::io(&folder, e))?;
    // The file the secret goes into is made before the request, so a folder it cannot be
    // made in refuses the command before the API hands out a secret.
    let side = Side::open(&path)?;
    let made = call!(
        admin,
        make_connector,
        name.as_str(),
        &types::ConnectorBody { ends, scopes }
    );
    let types::ConnectorMade {
        connector,
        secret,
        made,
        ends,
        scopes,
    } = match made {
        Ok(made) => made,
        Err(e) => {
            side.discard();
            return Err(e);
        }
    };
    side.keep(&connector, &path, secret.as_bytes())?;
    ctx.show(
        &serde_json::json!({"connector": connector, "made": made, "ends": ends, "file": path, "scopes": scopes}),
        || {
            format!(
                "connector {connector} ends at {ends}; its secret is in {}",
                path.display()
            )
        },
    )
}

/// An empty 0600 file this command made beside where a secret goes.
struct Side {
    path: PathBuf,
    file: File,
}

impl Side {
    /// Makes the file, never over one there: on failure there is nothing to remove.
    fn open(path: &Path) -> Result<Self, Error> {
        let fresh = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
        let side = path.with_extension(format!("{fresh}.part"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&side)
            .map_err(|e| Error::io(&side, e))?;
        Ok(Self { path: side, file })
    }

    /// Removes the file, which holds no secret; a failure is said on stderr.
    fn discard(self) {
        let Self { path, file } = self;
        drop(file);
        if let Err(e) = std::fs::remove_file(&path) {
            eprintln!("cm: {} was not removed: {e}", path.display());
        }
    }

    /// Writes the secret the API has just handed back, then links it at `path`, so `path`
    /// holds all of it or does not exist. When the link fails, this file is kept and named.
    fn keep(self, connector: &str, path: &Path, secret: &[u8]) -> Result<(), Error> {
        let Self {
            path: side,
            mut file,
        } = self;
        let written = file.write_all(secret).and_then(|()| file.sync_all());
        drop(file);
        if let Err(why) = written {
            if let Err(e) = std::fs::remove_file(&side) {
                eprintln!(
                    "cm: {} holds part of the secret and was not removed: {e}",
                    side.display()
                );
            }
            return Err(Error::SecretNotKept {
                connector: connector.to_owned(),
                path: path.to_owned(),
                aside: None,
                why,
            });
        }
        if let Err(why) = std::fs::hard_link(&side, path) {
            return Err(Error::SecretNotKept {
                connector: connector.to_owned(),
                path: path.to_owned(),
                aside: Some(side),
                why,
            });
        }
        if let Err(e) = std::fs::remove_file(&side) {
            eprintln!(
                "cm: {} is a second link to the secret and was not removed: {e}. Delete it",
                side.display()
            );
        }
        Ok(())
    }
}

async fn revoke(ctx: &Ctx, name: &Id, reason: String) -> Result<(), Error> {
    let admin = with(ctx.epoch()?, "admin")?;
    let view = call!(
        admin,
        revoke_connector,
        name.as_str(),
        &types::RevokeBody { reason }
    )?;
    // The secret file goes only once the API says this connector is revoked: it may be the
    // only copy of a secret that is still taken.
    let revocation = match &view.revoked {
        Some(r) if id::same(&view.connector, name.as_str()) => {
            format!("revoked at {} by {}: {}", r.at, r.by, r.reason)
        }
        _ => {
            return Err(Error::BadReply {
                operation: "revoke_connector",
                why: format!(
                    "asked to revoke {name}, it answered for {} with {}: the secret file is kept",
                    view.connector,
                    match view.revoked {
                        Some(_) => "a revocation",
                        None => "no revocation",
                    }
                ),
            });
        }
    };
    // The API keeps the spelling the connector was made with, which `add` named the file by.
    let path = secret_file(&view.connector)?;
    let deleted = match std::fs::remove_file(&path) {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(why) => {
            return Err(Error::SecretNotDeleted {
                connector: view.connector,
                path,
                why,
            });
        }
    };
    ctx.show(
        &serde_json::json!({"connector": view, "deleted": deleted.then_some(&path)}),
        || match deleted {
            true => format!(
                "connector {} {revocation}; deleted {}",
                view.connector,
                path.display()
            ),
            false => format!(
                "connector {} {revocation}; no secret file at {}",
                view.connector,
                path.display()
            ),
        },
    )
}

async fn list(ctx: &Ctx) -> Result<(), Error> {
    let admin = with(ctx.epoch()?, "admin")?;
    let answer = call!(admin, list_connectors)?;
    ctx.show(&answer, || {
        if answer.connectors.is_empty() {
            return "no connectors".to_owned();
        }
        answer
            .connectors
            .iter()
            .map(|c| {
                let state = match &c.revoked {
                    Some(r) => format!("revoked at {} by {}: {}", r.at, r.by, r.reason),
                    None => "standing".to_owned(),
                };
                format!(
                    "{} made {} ends {} {state}  {}",
                    c.connector,
                    c.made,
                    c.ends,
                    c.scopes.join(" ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}
