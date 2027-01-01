//! Connectors: one scoped secret each for a hosted client, made, revoked and listed with
//! an admin token. The secret the API hands back once goes into
//! `<token folder>/connectors/<name>.secret`, mode 0600 in a 0700 folder, and as
//! `src/tokens.rs` has it for a token, it is never printed, never an argument and never in
//! an error.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::api::{self, types};
use crate::error::Error;
use crate::id::{self, Id};
use crate::plan::{call, with};
use crate::{Ctx, strict, tokens};

const SELECTION_LIMIT: u64 = 8192;

pub fn help() -> String {
    format!(
        r#"A words grant lasts at most 15 minutes. Pick one completed window of up to
two hours in UTC seconds since 1970. Give all five coordinates exactly.
Use "" for thread only when the conversation is unthreaded.

Send one JSON object on stdin (up to {SELECTION_LIMIT} bytes). Use the private loopback
API for add and the usual API for revoke. Each command makes one request.

CM_API=http://127.0.0.1:8081 cm --epoch demo connector add sample --for 15m \
  --template mcp:use --template traces:words --trace-selection-stdin <<'JSON'
{{"transport":"sample-chat","kind":"room","container":"garden","channel":"fern",
 "thread":"","since":1700000000,"until":1700003600}}
JSON

cm --epoch demo connector revoke sample --reason "finished reading""#
    )
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Make a connector good for the duration from now, and write its secret into
    /// <folder>/connectors/<name>.secret, mode 0600; refused before any request when that
    /// file exists. Prints the file, the name and when it ends, never the secret (admin).
    #[command(after_help = help())]
    Add {
        name: Id,
        /// How long its secret is taken, such as 30d or 365d.
        #[arg(long = "for", value_parser = lifetime)]
        good_for: i64,
        /// Combine scopes or templates. Use chat_control explicitly for control.
        #[arg(long = "template", default_value = "chat")]
        choices: Vec<String>,
        /// Local TOML [templates] definitions.
        #[arg(long)]
        templates: Option<PathBuf>,
        /// Read one trace_selection object from stdin. Required only for traces:words.
        #[arg(long)]
        trace_selection_stdin: bool,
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
            trace_selection_stdin,
        } => {
            let scopes = tokens::Selection { choices, templates }.resolve()?;
            let body = types::ConnectorBody {
                trace_selection: selection(&scopes, trace_selection_stdin, good_for)?,
                ends: tokens::ends(tokens::now(), good_for)?,
                scopes,
            };
            add(ctx, &name, body).await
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

fn selection(
    scopes: &[String],
    from_stdin: bool,
    good_for: i64,
) -> Result<Option<types::TraceSelection>, Error> {
    if !from_stdin && !scopes.iter().any(|scope| scope == "traces:words") {
        return Ok(None);
    }
    if !from_stdin || scopes != ["mcp:use", "traces:words"] {
        return Err(Error::Input(
            "use --trace-selection-stdin with exactly mcp:use and traces:words".into(),
        ));
    }
    if good_for > 15 * 60 {
        return Err(Error::Input(
            "traces:words requires --for 15m or less".into(),
        ));
    }

    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(SELECTION_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|why| Error::io(Path::new("stdin"), why))?;
    if bytes.len() as u64 > SELECTION_LIMIT {
        return Err(Error::Input(format!(
            "give at most {SELECTION_LIMIT} bytes on stdin for trace_selection"
        )));
    }
    // Both serde and the strict read-back can quote private input in their messages.
    let selection: types::TraceSelection = strict::from_slice(&bytes).map_err(|why| {
        use serde_json::error::Category;
        let cause = match why.classify() {
            Category::Eof => "incomplete JSON",
            Category::Syntax => "invalid JSON or trailing input",
            Category::Data => "expected one object with the seven required fields",
            Category::Io => "could not read JSON",
        };
        Error::Input(format!(
            "invalid trace_selection on stdin ({cause}). See cm connector add --help"
        ))
    })?;
    if selection.transport.is_empty()
        || selection.kind.is_empty()
        || selection.container.is_empty()
        || selection.channel.is_empty()
    {
        return Err(Error::Input(
            "give all five trace_selection coordinates. Only thread may be empty".into(),
        ));
    }
    if !(1..=7200).contains(&selection.until.saturating_sub(selection.since))
        || selection.until > tokens::now()
    {
        return Err(Error::Input(
            "give a completed trace_selection window of at most two hours with since before until"
                .into(),
        ));
    }
    Ok(Some(selection))
}

/// A refusal sentence or malformed answer may quote the selection. Only a
/// documented problem code is safe to repeat from the response.
fn words_error(mut error: Error) -> Error {
    match &mut error {
        Error::Refused(types::Problem::Plain(p)) | Error::Token(types::Problem::Plain(p)) => {
            p.sentence = "check the private listener, admin token and trace_selection".into();
        }
        Error::Upgrade { .. } => {
            return Error::Input("refused upgrade_required: run cm upgrade".into());
        }
        Error::Unavailable(why) => {
            *why = "check cm connector list before trying again".into();
        }
        Error::BadReply { .. } | Error::UnknownKey { .. } | Error::Refused(_) | Error::Token(_) => {
            return Error::BadReply {
                operation: "make_connector",
                why: "unexpected words grant response. Check cm connector list before trying again"
                    .into(),
            };
        }
        _ => {}
    }
    error
}

async fn add(ctx: &Ctx, name: &Id, body: types::ConnectorBody) -> Result<(), Error> {
    let path = secret_file(name.as_str())?;
    match std::fs::symlink_metadata(&path) {
        Ok(_) => return Err(Error::SecretExists(path)),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(&path, e)),
    }
    let admin = with(ctx.epoch()?, "admin")?;
    let folder = folder()?;
    tokens::make_folder(&folder)?;
    std::fs::set_permissions(&folder, Permissions::from_mode(0o700))
        .map_err(|e| Error::io(&folder, e))?;
    // The file the secret goes into is made before the request, so a folder it cannot be
    // made in refuses the command before the API hands out a secret.
    let side = Side::open(&path)?;
    let made = call!(admin, make_connector, name.as_str(), &body);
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
            return Err(if body.trace_selection.is_some() {
                words_error(e)
            } else {
                e
            });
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
