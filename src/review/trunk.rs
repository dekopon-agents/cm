//! The diff and whole, line-numbered files from the head tree.
//! Read blobs by object id so neither a symlink nor a checkout filter changes the input.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use super::Failure;
use crate::Error;
use crate::git::{self, Oid};

pub(crate) const CAP: usize = 120_000;

/// What the reader does with the text, ahead of it.
const USE: &str = "This is the change's diff and every touched file that fit, whole and line-numbered at the head. Read it first, cite it directly, and don't fetch the diff again. For anything else, read in batches: several files or ranges in one tool call. The files that didn't fit are listed at the end.";

#[derive(Debug)]
pub enum Refusal {
    Empty(String),
    Nul(String),
    TooLarge { spec: String, cap: usize },
    Encoding(&'static str, std::str::Utf8Error),
    Newline(String),
    Raw,
    Size(String, std::num::ParseIntError),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty(spec) => write!(f, "the diff {spec} is empty"),
            Self::Nul(spec) => write!(f, "the diff {spec} holds a NUL byte"),
            Self::TooLarge { spec, cap } => write!(
                f,
                "the diff {spec} and file list exceed the {cap} B trunk cap"
            ),
            Self::Encoding(what, e) => write!(f, "non-UTF-8 {what}: {e}"),
            Self::Newline(path) => write!(f, "changed path contains a newline: {path:?}"),
            Self::Raw => f.write_str("malformed git diff --raw output"),
            Self::Size(path, e) => write!(f, "reading the size of {path:?}: {e}"),
        }
    }
}

impl From<Refusal> for Error {
    fn from(why: Refusal) -> Error {
        Error::Review(Failure::Trunk(why))
    }
}

fn diff(dir: &Path, spec: &str, options: &[&str]) -> Result<Vec<u8>, Error> {
    let mut args = vec![
        "-c",
        "core.attributesFile=/dev/null",
        "diff",
        "--ignore-submodules=none",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-M",
    ];
    args.extend(options);
    args.extend([spec, "--"]);
    git::bytes(dir, &args)
}

struct Change {
    path: String,
    old: Option<String>,
    oid: String,
    skip: Option<&'static str>,
}

fn changes(dir: &Path, spec: &str) -> Result<Vec<Change>, Error> {
    let raw = diff(dir, spec, &["--raw", "-z", "--no-abbrev"])?;
    let text = std::str::from_utf8(&raw).map_err(|e| Refusal::Encoding("changed path", e))?;
    let mut fields = text.split_terminator('\0');
    let mut rows = Vec::new();
    while let Some(meta) = fields.next() {
        let parts: Vec<_> = meta.split_whitespace().collect();
        let [_, mode, _, oid, status] = parts[..] else {
            return Err(Refusal::Raw.into());
        };
        let mut name = || {
            let path = fields.next().ok_or(Refusal::Raw)?;
            if path.contains('\n') {
                return Err(Refusal::Newline(path.into()));
            }
            Ok(path.to_owned())
        };
        let old = status.starts_with(['R', 'C']).then(&mut name).transpose()?;
        let path = name()?;
        let skip = match (status, mode, path.rsplit('/').next()) {
            ("D", _, _) => Some("deleted"),
            (_, "160000", _) => Some("submodule"),
            (_, "120000", _) => Some("symlink"),
            (_, _, Some("Cargo.lock" | "package-lock.json" | "yarn.lock")) => Some("lock file"),
            _ => None,
        };
        rows.push(Change {
            path,
            old,
            oid: oid.into(),
            skip,
        });
    }
    Ok(rows)
}

fn block(title: &str, language: &str, body: &str) -> String {
    let longest = body
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default();
    let fence = "`".repeat(4.max(longest + 1));
    format!("### {title}\n\n{fence}{language}\n{body}{fence}\n\n")
}

pub(crate) fn build(
    dir: &Path,
    base: &Oid,
    head: &Oid,
    previous: Option<&Oid>,
    cap: usize,
) -> Result<String, Error> {
    render(dir, base, head, previous, cap, USE)
}

pub(crate) fn for_builder(dir: &Path, base: &Oid, head: &Oid) -> Result<String, Error> {
    let intro = format!(
        "This is the change as it stands at pull request head `{head}`. Start from the findings. Read other files several at a time in one tool call."
    );
    render(dir, base, head, None, CAP, &intro)
}

fn render(
    dir: &Path,
    base: &Oid,
    head: &Oid,
    previous: Option<&Oid>,
    cap: usize,
    intro: &str,
) -> Result<String, Error> {
    let whole = format!("{base}...{head}");
    let spec = previous.map_or_else(|| whole.clone(), |prev| format!("{prev}..{head}"));
    let bytes = diff(dir, &spec, &[])?;
    if bytes.trim_ascii().is_empty() {
        return Err(Refusal::Empty(spec).into());
    }
    if bytes.contains(&0) {
        return Err(Refusal::Nul(spec).into());
    }
    let over = || Refusal::TooLarge {
        spec: spec.clone(),
        cap,
    };
    if bytes.len() > cap {
        return Err(over().into());
    }
    let patch = std::str::from_utf8(&bytes).map_err(|e| Refusal::Encoding("diff", e))?;
    let mut out = format!(
        "{intro}\n\n## Trunk\n\nRaw source at `{head}`. The round's diff, then whole files touched by `{whole}`, line-numbered at the head.\n\n"
    );
    out.push_str(&block(
        &format!("Diff: `git diff {spec}` ({} B)", bytes.len()),
        "diff",
        patch,
    ));

    let mut current = BTreeSet::new();
    if previous.is_some() {
        current.extend(changes(dir, &spec)?.into_iter().map(|c| c.path));
    }
    let mut files = Vec::new();
    let mut omitted = String::new();
    for Change {
        path,
        old,
        oid,
        skip,
    } in changes(dir, &whole)?
    {
        if let Some(reason) = skip {
            omitted.push_str(&format!("- `{path}`: {reason}\n"));
            continue;
        }
        let size = git::git(dir, &["cat-file", "-s", &oid])?
            .parse::<usize>()
            .map_err(|e| Refusal::Size(path.clone(), e))?;
        files.push((!current.contains(&path), size, path, oid, old));
    }
    // Reserve space for every omission first. Carrying a file replaces its listing,
    // so a later omission can never push an already assembled trunk over budget.
    files.sort();
    let mut candidates = Vec::new();
    for (_, size, path, oid, old) in files {
        if size > cap {
            omitted.push_str(&format!("- `{path}`: {size} B, over the cap\n"));
            continue;
        }
        let blob = git::bytes(dir, &["cat-file", "blob", &oid])?;
        if blob.contains(&0) {
            omitted.push_str(&format!("- `{path}`: binary\n"));
            continue;
        }
        let text = match std::str::from_utf8(&blob) {
            Ok(text) => text,
            Err(e) => {
                omitted.push_str(&format!("- `{path}`: not UTF-8 ({e})\n"));
                continue;
            }
        };
        let mut body = String::new();
        let mut count = 0;
        for line in text.split_terminator('\n') {
            count += 1;
            body.push_str(&format!("{count:>6}\t{line}\n"));
        }
        if body.is_empty() {
            body.push_str("(empty file)\n");
        }
        let rename = old
            .map(|name| format!(", renamed from `{name}`"))
            .unwrap_or_default();
        let title = format!("`{path}` at the head ({size} B, {count} lines{rename})");
        candidates.push((
            format!("- `{path}`: {size} B, did not fit\n"),
            block(&title, "", &body),
        ));
    }
    const TAIL: &str = "### Not carried\n\n";
    let mut reserved = omitted.len() + candidates.iter().map(|(line, _)| line.len()).sum::<usize>();
    for (line, file) in candidates {
        let left = reserved - line.len();
        let tail = if left == 0 { 0 } else { TAIL.len() };
        if out.len() + file.len() + left + tail <= cap {
            out.push_str(&file);
            reserved = left;
        } else {
            omitted.push_str(&line);
        }
    }
    if !omitted.is_empty() {
        out.push_str(TAIL);
        out.push_str(&omitted);
    }
    if out.len() > cap {
        return Err(over().into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(dir: &Path, path: &str, bytes: &[u8]) -> Oid {
        std::fs::write(dir.join(path), bytes).unwrap();
        git::git(dir, &["add", "--all"]).unwrap();
        git::git(dir, &["commit", "-qm", "change"]).unwrap();
        git::head(dir).unwrap()
    }

    #[test]
    fn refuses_empty_oversize_nul_and_unrepresentable_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, _, _) = git::tests::repository(tmp.path());
        let base = git::head(&dir).unwrap();
        let refusal = |head| match build(&dir, &base, &head, None, CAP) {
            Err(Error::Review(Failure::Trunk(reason))) => reason,
            other => panic!("expected refusal, got {other:?}"),
        };
        assert!(matches!(refusal(base.clone()), Refusal::Empty(_)));
        assert!(matches!(
            refusal(change(&dir, "large", &vec![b'x'; CAP])),
            Refusal::TooLarge { .. }
        ));
        std::fs::remove_file(dir.join("large")).unwrap();
        std::fs::write(dir.join(".gitattributes"), "data diff\n").unwrap();
        assert!(matches!(
            refusal(change(&dir, "data", b"x\0y\n")),
            Refusal::Nul(_)
        ));
        assert!(matches!(
            refusal(change(&dir, "data", b"\xff")),
            Refusal::Encoding("diff", _)
        ));
        std::fs::remove_file(dir.join("data")).unwrap();
        assert!(matches!(
            refusal(change(&dir, "two\nlines", b"text")),
            Refusal::Newline(_)
        ));
    }

    #[test]
    fn cap_counts_fences_numbers_and_omissions_without_cutting_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, _, _) = git::tests::repository(tmp.path());
        let base = git::head(&dir).unwrap();
        std::fs::write(dir.join("one"), "````\n").unwrap();
        std::fs::write(dir.join("Cargo.lock"), "generated").unwrap();
        std::fs::rename(dir.join("cards/card-1.md"), dir.join("renamed")).unwrap();
        let head = change(&dir, "big", "æ\n".repeat(100).as_bytes());
        let trunk = |cap| build(&dir, &base, &head, None, cap).unwrap();
        let all = trunk(CAP);
        assert!(all.starts_with(USE));
        assert_eq!(trunk(all.len()), all);
        assert!(all.contains("   100\tæ\n"));
        let limited = trunk(all.len() - 1);
        assert!(limited.len() < all.len());
        assert!(limited.contains("`big`: 300 B, did not fit"));
        assert!(!limited.contains("\tæ"));
        assert!(limited.contains("`Cargo.lock`: lock file"));
        assert!(limited.contains("renamed from `cards/card-1.md`"));
        assert!(limited.contains("`````\n     1\t````\n`````"));
    }
}
