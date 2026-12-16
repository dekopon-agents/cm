//! Connectors: one read-only secret each for a hosted client, made, revoked and listed with
//! an admin token. The secret the API hands back once goes into
//! `<token folder>/connectors/<name>.secret`, mode 0600 in a 0700 folder, and as
//! `src/tokens.rs` has it for a token, it is never printed, never an argument and never in
//! an error.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::api::{self, types};
use crate::error::Error;
use crate::id::Id;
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
        #[arg(long = "for", value_parser = tokens::seconds)]
        good_for: i64,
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
        Command::Add { name, good_for } => add(ctx, &name, good_for).await,
        Command::Revoke { name, reason } => revoke(ctx, &name, reason).await,
        Command::List => list(ctx).await,
    }
}

fn folder() -> Result<PathBuf, Error> {
    Ok(tokens::root()?.join("connectors"))
}

fn secret_file(name: &Id) -> Result<PathBuf, Error> {
    Ok(folder()?.join(format!("{}.secret", name.as_str())))
}

async fn add(ctx: &Ctx, name: &Id, good_for: i64) -> Result<(), Error> {
    let path = secret_file(name)?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return Err(Error::SecretExists(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(&path, e)),
    }
    let ends = tokens::ends(tokens::now(), good_for)?;
    let admin = with(ctx.epoch()?, "admin")?;
    tokens::make_folder(&tokens::root()?)?;
    tokens::make_folder(&folder()?)?;
    let types::ConnectorMade {
        connector,
        secret,
        made,
        ends,
    } = call!(
        admin,
        make_connector,
        name.as_str(),
        &types::ConnectorBody { ends }
    )?;
    keep(&connector, &path, secret.as_bytes())?;
    ctx.show(
        &serde_json::json!({"connector": connector, "made": made, "ends": ends, "file": path}),
        || {
            format!(
                "connector {connector} ends at {ends}; its secret is in {}",
                path.display()
            )
        },
    )
}

/// Writes a secret the API has just handed back to `path`, never over a file there: into
/// a 0600 file beside it, then one link, so `path` holds all of it or does not exist. When
/// the link fails, the file beside it is kept and named.
fn keep(connector: &str, path: &Path, secret: &[u8]) -> Result<(), Error> {
    let fresh = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let side = path.with_extension(format!("{fresh}.part"));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&side)
        .and_then(|mut file| {
            file.write_all(secret)?;
            file.sync_all()
        });
    if let Err(why) = written {
        if let Err(e) = std::fs::remove_file(&side)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!(file = %side.display(), error = %e, "a partly written secret file was not removed");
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
        tracing::warn!(file = %side.display(), error = %e,
            "a second link to the secret was not removed: delete it");
    }
    Ok(())
}

async fn revoke(ctx: &Ctx, name: &Id, reason: String) -> Result<(), Error> {
    let path = secret_file(name)?;
    let admin = with(ctx.epoch()?, "admin")?;
    let view = call!(
        admin,
        revoke_connector,
        name.as_str(),
        &types::RevokeBody { reason }
    )?;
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
    let revocation = match &view.revoked {
        Some(r) => format!("revoked at {} by {}: {}", r.at, r.by, r.reason),
        None => "not revoked".to_owned(),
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
                format!("{} made {} ends {} {state}", c.connector, c.made, c.ends)
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}
