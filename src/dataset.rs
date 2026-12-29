//! One epoch's retained gates, in API order, with one size per distinct owned pull.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::{
    self,
    types::{DatasetRow, GatePage, Problem, ProblemPlainCode},
};
use crate::plan::{call, with};
use crate::run::logging::diagnostic;
use crate::{Ctx, Error, Id, spend, strict};

pub const HELP: &str = "cm --epoch demo dataset export --out gates.ndjson

One gh lookup per distinct pull owned by finished work. To retry missing sizes,
give --sizes gates.ndjson and a new --out path.";

#[derive(clap::Subcommand)]
pub enum Command {
    /// Write a header and one JSON line per gate, in sequence order.
    #[command(after_help = HELP)]
    Export {
        /// New file to create.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        /// Include events through this sequence (default: latest).
        #[arg(long, value_name = "SEQ")]
        as_of: Option<u64>,
        /// Reuse pull sizes from an earlier export.
        #[arg(long, value_name = "FILE")]
        sizes: Option<PathBuf>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schema: u32,
    epoch: String,
    lineage: String,
    as_of: u64,
    feature_version: u32,
    feature_names: Vec<String>,
    rows: u64,
    sha256: String,
}

type Sizes = HashMap<String, Option<u64>>;

fn owned(row: &DatasetRow) -> Option<&str> {
    let outcome = &row.outcome;
    outcome
        .pull
        .as_deref()
        .filter(|_| outcome.finished && outcome.owns_pull)
}

fn reuse(path: &Path, sizes: &mut Sizes) -> Result<(), Error> {
    let io = |e| Error::io(path, e);
    let mut reader = BufReader::new(File::open(path).map_err(io)?);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line).map_err(io)?;
    let invalid = |e| {
        Error::Input(format!(
            "--sizes {}: {e}. Retry without --sizes",
            path.display()
        ))
    };
    let header: Header = strict::from_slice(&line).map_err(invalid)?;
    let mut hash = Sha256::new();
    let mut rows = 0;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(io)? == 0 {
            break;
        }
        hash.update(&line);
        rows += 1;
        let mut value: Value = serde_json::from_slice(&line).map_err(invalid)?;
        let lines = value
            .get_mut("outcome")
            .and_then(Value::as_object_mut)
            .and_then(|o| o.remove("changed_lines"))
            .map(strict::from_value::<u64>)
            .transpose()
            .map_err(invalid)?;
        let row: DatasetRow = strict::from_value(value).map_err(invalid)?;
        if let (Some(url), Some(n)) = (owned(&row), lines) {
            sizes.insert(url.to_owned(), Some(n));
        }
    }
    if rows != header.rows || crate::hex(&hash.finalize()) != header.sha256 {
        return Err(Error::Input(format!(
            "--sizes {}: row count or sha256 mismatch. Retry without --sizes",
            path.display()
        )));
    }
    Ok(())
}

fn row_line(
    row: &DatasetRow,
    sizes: &mut Sizes,
    missing_sizes: &mut usize,
) -> serde_json::Result<Vec<u8>> {
    let mut value = serde_json::to_value(row)?;
    if let Some(url) = owned(row) {
        let size = sizes
            .entry(url.to_owned())
            .or_insert_with(|| match spend::pull_size(url) {
                Ok((lines, _)) => Some(lines),
                Err(error) => {
                    *missing_sizes += 1;
                    if *missing_sizes == 1 {
                        diagnostic!("cm: pull size unavailable for {url}: {error}");
                    } else {
                        tracing::warn!(%error, "pull size unavailable");
                    }
                    None
                }
            });
        if let Some(lines) = size {
            value["outcome"]["changed_lines"] = json!(lines);
        }
    }
    let mut line = serde_json::to_vec(&value)?;
    line.push(b'\n');
    Ok(line)
}

async fn read(
    epoch: &Id,
    after: Option<&str>,
    as_of: Option<u64>,
    lineage: Option<&str>,
) -> Result<GatePage, Error> {
    let client = with(epoch, "read")?;
    call!(
        client,
        list_dataset_gates,
        epoch.as_str(),
        after,
        as_of,
        lineage
    )
    .map_err(|mut error| {
        if let Error::Refused(Problem::Plain(problem)) = &mut error {
            match problem.code {
                ProblemPlainCode::NoPath => problem
                    .sentence
                    .push_str(" Upgrade the API to use dataset export."),
                ProblemPlainCode::HistoryUnavailable => {
                    problem.sentence.push_str(" Start a new export.")
                }
                _ => {}
            }
        }
        error
    })
}

impl Command {
    pub async fn run(self, ctx: &Ctx) -> Result<(), Error> {
        let Self::Export { out, as_of, sizes } = self;
        let io = |e| Error::io(&out, e);
        match out.symlink_metadata() {
            Ok(_) => {
                return Err(Error::Input(format!(
                    "{} already exists. Choose a new --out path",
                    out.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e)),
        }
        let epoch = ctx.epoch()?;
        let mut pulls = Sizes::new();
        let mut missing_sizes = 0;
        if let Some(path) = sizes {
            reuse(&path, &mut pulls)?;
        }
        // Spool the exact bytes being hashed until we can write the header.
        let dir = out.parent().unwrap_or(Path::new("."));
        let mut body = tempfile::tempfile_in(dir).map_err(io)?;
        let mut hash = Sha256::new();
        let mut cursors = HashSet::new();
        let mut page = read(epoch, None, as_of, None).await?;
        let mut header = Header {
            epoch: epoch.to_string(),
            lineage: page.lineage.clone(),
            as_of: as_of.unwrap_or(page.as_of),
            schema: page.schema,
            feature_version: page.feature_version,
            feature_names: page.feature_names.clone(),
            rows: 0,
            sha256: String::new(),
        };
        loop {
            if page.lineage != header.lineage
                || page.as_of != header.as_of
                || page.schema != header.schema
                || page.feature_version != header.feature_version
                || page.feature_names != header.feature_names
            {
                return Err(Error::BadReply {
                    operation: "list_dataset_gates",
                    why: "lineage, as_of or schema changed. Start a new export".into(),
                });
            }
            for row in &page.rows {
                let line =
                    row_line(row, &mut pulls, &mut missing_sizes).map_err(|e| io(e.into()))?;
                body.write_all(&line).map_err(io)?;
                hash.update(&line);
                header.rows += 1;
            }
            let Some(after) = page.next else { break };
            if !cursors.insert(after.clone()) {
                return Err(Error::BadReply {
                    operation: "list_dataset_gates",
                    why: "repeated cursor. Start a new export".into(),
                });
            }
            page = read(
                epoch,
                Some(&after),
                Some(header.as_of),
                Some(&header.lineage),
            )
            .await?;
        }
        header.sha256 = crate::hex(&hash.finalize());
        body.rewind().map_err(io)?;
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
        serde_json::to_writer(&mut file, &header).map_err(|e| io(e.into()))?;
        file.write_all(b"\n").map_err(io)?;
        io::copy(&mut body, &mut file).map_err(io)?;
        file.as_file().sync_all().map_err(io)?;
        file.persist_noclobber(&out).map_err(|e| io(e.error))?;

        ctx.answer(&json!({
            "rows": header.rows, "as_of": header.as_of,
            "sha256": header.sha256, "missing_sizes": missing_sizes
        }))
    }
}
