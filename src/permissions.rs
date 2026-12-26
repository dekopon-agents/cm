//! What the workers cm starts may do, from one file, `permissions.toml`, in the folder above the
//! lane table's. A harness line in the settings asks for it with `{permissions}` as an argument
//! of its own, which each start replaces with that harness's own settings.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::Error;
use crate::reason::one_line;
use crate::setup;
use crate::spawn::{Class, Mode, Spec};
use crate::worktree;

pub(crate) const FILE: &str = "permissions.toml";
const CLAUDE_SETTINGS: &str = "claude-settings.json";
/// The argument of a harness line that these settings replace.
pub(crate) const ARGUMENT: &str = "{permissions}";
/// Codex reads command rules only from a file, in a folder it trusts.
const RULES: &str = ".codex/rules/cm.rules";
/// The settings can hold a secret, and any user of the machine can read a program's arguments. So
/// Claude gets them in this file, in the folder Git already ignores.
const SETTINGS: &str = ".cm/claude-settings.json";
const HEADER: &str = "# cm writes this file at each start, from its permissions.toml.\n";
/// Claude's own list, which ours goes after.
const DEFAULTS: &str = "$defaults";

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Lists {
    trusted: Vec<String>,
    allow: Vec<String>,
    stop: Vec<String>,
    /// The commands Codex shows its judge, each by its first words. Claude's judge sees them all.
    look_at: Vec<Vec<String>>,
}

/// `permissions.toml`, with Claude's settings file from beside it.
pub(crate) struct File {
    lists: Lists,
    claude: Map<String, Value>,
}

impl File {
    /// The file in the folder above the one the lane table `lanes` is in.
    pub(crate) fn above(lanes: &Path) -> Result<Self, Error> {
        let lanes = std::path::absolute(lanes).map_err(|e| Error::io(lanes, e))?;
        let folder = above(&lanes).ok_or_else(|| {
            Error::Input(format!(
                "{} has no folder above its own for {FILE}",
                lanes.display()
            ))
        })?;
        let path = folder.join(FILE);
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        let lists = toml::from_str(&text).map_err(|e| {
            Error::Input(format!("{}: {}", path.display(), one_line(&e.to_string())))
        })?;
        let path = folder.join(CLAUDE_SETTINGS);
        let mut claude: Map<String, Value> = match fs::read(&path) {
            Ok(text) => serde_json::from_slice(&text)
                .map_err(|e| Error::Input(format!("{}: {e}", path.display())))?,
            Err(e) if e.kind() == ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(Error::io(&path, e)),
        };
        if claude.remove("autoMode").is_some() {
            return Err(Error::Input(format!(
                "{}: autoMode comes from {FILE}. Move its sentences there",
                path.display()
            )));
        }
        Ok(Self { lists, claude })
    }

    fn claude(&self) -> Permissions {
        let after_defaults = |sentences: &[String]| {
            let all = std::iter::once(DEFAULTS).chain(sentences.iter().map(String::as_str));
            Value::from_iter(all)
        };
        let mut settings = self.claude.clone();
        settings.insert(
            "autoMode".to_owned(),
            json!({
                "environment": after_defaults(&self.lists.trusted),
                "allow": after_defaults(&self.lists.allow),
                "soft_deny": after_defaults(&self.lists.stop),
            }),
        );
        Permissions::Claude { settings }
    }

    /// The policy replaces Codex's own, so it also says how to judge what no sentence covers.
    fn codex(&self) -> Permissions {
        let mut policy =
            "The agent works unattended and without a sandbox. Judge what it asks to run by \
             the sentences below."
                .to_owned();
        for (heading, sentences) in [
            (
                "Trusted. Reading, cloning and downloading from these is ordinary work",
                &self.lists.trusted,
            ),
            ("Allowed", &self.lists.allow),
            (
                "Refused, unless the task the agent was given asks for exactly that",
                &self.lists.stop,
            ),
        ] {
            if !sentences.is_empty() {
                policy.push_str(&format!("\n\n{heading}:\n- {}", sentences.join("\n- ")));
            }
        }
        policy.push_str(
            "\n\nFor anything else, allow ordinary software work. Refuse what would lose data, \
             give away a secret, or can't be undone.",
        );
        Permissions::Codex {
            policy,
            look_at: self.lists.look_at.clone(),
        }
    }
}

/// The folder above the one `file` is in, also when its path ends that one in `..`.
fn above(file: &Path) -> Option<PathBuf> {
    let folder = file.parent()?;
    match folder.components().next_back() {
        Some(Component::ParentDir) => Some(folder.join("..")),
        _ => folder.parent().map(Path::to_owned),
    }
}

/// How many commands, in words.
pub(crate) fn commands(count: u64) -> String {
    format!("{count} command{}", if count == 1 { "" } else { "s" })
}

/// What makes a harness's permissions from the file, for the harnesses cm knows the settings of.
fn filler(harness: &str) -> Option<fn(&File) -> Permissions> {
    match harness {
        "claude-print" => Some(File::claude),
        "codex-exec" => Some(File::codex),
        _ => None,
    }
}

/// Whether the line `args` of `harness` can't start without the file.
pub(crate) fn needed(harness: &str, args: &[String]) -> bool {
    filler(harness).is_some() && args.iter().any(|arg| arg == ARGUMENT)
}

/// Why a harness of the settings gives no command to start.
pub(crate) enum Unfilled {
    NoCommand {
        harness: String,
    },
    /// Its line asks for permissions, and the file with them can't be used.
    File {
        harness: String,
        why: String,
    },
    /// Its line asks for permissions, and cm knows no settings of that harness's.
    Unknown {
        harness: String,
    },
}

impl fmt::Display for Unfilled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCommand { harness } => {
                write!(f, "harness {harness} has no command in settings")
            }
            Self::File { harness, why } => {
                write!(f, "harness {harness} asks for {ARGUMENT}: {why}")
            }
            Self::Unknown { harness } => write!(
                f,
                "harness {harness} asks for {ARGUMENT}, which cm fills only for codex-exec and claude-print"
            ),
        }
    }
}

/// One harness's permissions.
#[derive(Clone)]
pub(crate) enum Permissions {
    Claude {
        settings: Map<String, Value>,
    },
    Codex {
        policy: String,
        look_at: Vec<Vec<String>>,
    },
}

/// Why the installed program does not take the permissions.
pub(crate) enum Unfit {
    /// No argument of the harness line is the program.
    NoProgram(&'static str),
    Scratch(Error),
    Refused {
        program: String,
        version: String,
        said: String,
    },
}

impl Unfit {
    fn refused(program: &str, scratch: &Path, said: String) -> Self {
        let version = self::said(program, &["--version".to_owned()], scratch);
        Self::Refused {
            program: program.to_owned(),
            version: version.map_or_else(
                |why| format!("version unknown: {why}"),
                |version| one_line(&version),
            ),
            said,
        }
    }
}

impl fmt::Display for Unfit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProgram(name) => write!(
                f,
                "no argument names the program {name}, so cm can't check {ARGUMENT} against it"
            ),
            Self::Scratch(why) => write!(f, "cm can't check {ARGUMENT}: {why}"),
            Self::Refused {
                program,
                version,
                said,
            } => write!(
                f,
                "{program} ({version}) does not take the settings from {FILE}: {said}"
            ),
        }
    }
}

/// A JSON string is also a TOML one and one of a Codex rule, on one line whatever is in it.
fn quoted(text: &str) -> String {
    Value::from(text).to_string()
}

/// Codex's `-c` settings for a worker in `folder`, which has its links resolved.
fn codex_settings(policy: &str, folder: &Path) -> Result<[String; 4], Error> {
    let trusted = folder
        .to_str()
        .ok_or_else(|| Error::Input(format!("{} is not UTF-8", folder.display())))?;
    Ok([
        "approval_policy=\"on-request\"".to_owned(),
        "approvals_reviewer=\"auto_review\"".to_owned(),
        format!("auto_review.policy={}", quoted(policy)),
        // One table: `-c` would split a dotted key at the dots of the path.
        format!(
            "projects={{{}={{trust_level=\"trusted\"}}}}",
            quoted(trusted)
        ),
    ])
}

fn rules(look_at: &[Vec<String>]) -> String {
    let mut rules = HEADER.to_owned();
    for prefix in look_at {
        let pattern = Value::from(prefix.clone());
        rules.push_str(&format!(
            "prefix_rule(pattern={pattern}, decision=\"prompt\")\n"
        ));
    }
    rules
}

/// Puts the rules in `dir`, in place of an earlier start's. A file cm didn't write stays.
fn lay_rules(dir: &Path, look_at: &[Vec<String>], checkout: bool) -> Result<(), Error> {
    let path = dir.join(RULES);
    match fs::read_to_string(&path) {
        Ok(text) if !text.starts_with(HEADER) => {
            return Err(Error::Input(format!(
                "{} is the repository's own, and cm's rules for Codex go there",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(&path, e)),
    }
    if checkout {
        worktree::exclude(dir, &format!("/{RULES}"))?;
    }
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).map_err(|e| Error::io(folder, e))?;
    }
    fs::write(&path, rules(look_at)).map_err(|e| Error::io(&path, e))
}

/// Puts Claude's settings in `dir`, in place of an earlier start's, and gives the file's path.
/// Only the owner can read it, from before anything is in it.
fn lay_settings(dir: &Path, settings: &Map<String, Value>) -> Result<String, Error> {
    let path = dir.join(SETTINGS);
    let argument = (path.to_str())
        .ok_or_else(|| Error::Input(format!("{} is not UTF-8", path.display())))?
        .to_owned();
    let folder = path.parent().unwrap_or(dir);
    fs::create_dir_all(folder).map_err(|e| Error::io(folder, e))?;
    setup::prepared(folder, settings)?
        .persist(&path)
        .map_err(|e| Error::io(&path, e.error))?;
    Ok(argument)
}

impl Permissions {
    /// The harness's arguments for a start in `folder`, once the file it reads is there.
    /// `checkout` says whether that is a Git checkout, whose Git must then ignore Codex's rules.
    fn lay(&self, folder: &Path, checkout: bool) -> Result<Vec<String>, Error> {
        let mut arguments: Vec<String> = Vec::new();
        match self {
            Self::Claude { settings } => {
                arguments.extend(
                    ["--permission-mode", "auto", "--setting-sources", "project"].map(String::from),
                );
                arguments.extend(["--settings".to_owned(), lay_settings(folder, settings)?]);
            }
            Self::Codex { policy, look_at } => {
                lay_rules(folder, look_at, checkout)?;
                arguments.extend(
                    [
                        "--ignore-user-config",
                        "--strict-config",
                        "-s",
                        "danger-full-access",
                    ]
                    .map(String::from),
                );
                for setting in codex_settings(policy, folder)? {
                    arguments.extend(["-c".to_owned(), setting]);
                }
            }
        }
        Ok(arguments)
    }

    fn program(&self) -> &'static str {
        match self {
            Self::Claude { .. } => "claude",
            Self::Codex { .. } => "codex",
        }
    }

    /// Has `program` read these settings, in the empty folder `scratch` and with none of its
    /// user's own. No model runs.
    fn check(&self, program: &str, scratch: &Path) -> Result<(), Unfit> {
        let refused = |said| Unfit::refused(program, scratch, said);
        let say = |args: &[String]| said(program, args, scratch).map_err(refused);
        match self {
            Self::Codex { policy, look_at } => {
                let mut args = Vec::new();
                for setting in codex_settings(policy, scratch).map_err(Unfit::Scratch)? {
                    args.extend(["-c".to_owned(), setting]);
                }
                // `--strict-config` is only for a run. Here Codex fails on a setting it doesn't
                // know without it.
                args.extend(["features", "list"].map(String::from));
                say(&args)?;
                lay_rules(scratch, look_at, false).map_err(Unfit::Scratch)?;
                for prefix in look_at {
                    let mut args = ["execpolicy", "check", "--rules", RULES]
                        .map(String::from)
                        .to_vec();
                    args.extend(prefix.iter().cloned());
                    let answer = say(&args)?;
                    let prompts = serde_json::from_str::<Value>(&answer)
                        .is_ok_and(|answer| answer["decision"] == "prompt");
                    if !prompts {
                        return Err(refused(format!(
                            "its rule for {:?} answers {}",
                            prefix.join(" "),
                            one_line(&answer)
                        )));
                    }
                }
            }
            Self::Claude { settings } => {
                let mut args = ["--setting-sources", "project", "--settings"]
                    .map(String::from)
                    .to_vec();
                args.push(lay_settings(scratch, settings).map_err(Unfit::Scratch)?);
                args.extend(["auto-mode", "config"].map(String::from));
                let answer = say(&args)?;
                let kept: Value = serde_json::from_str(&answer).map_err(|why| {
                    refused(format!(
                        "`auto-mode config` gave no JSON ({why}): {}",
                        one_line(&answer)
                    ))
                })?;
                for (list, ours) in settings["autoMode"].as_object().into_iter().flatten() {
                    let kept = kept[list].as_array().map_or(&[][..], Vec::as_slice);
                    let mut ours = ours.as_array().into_iter().flatten();
                    if let Some(lost) =
                        ours.find(|sentence| *sentence != DEFAULTS && !kept.contains(sentence))
                    {
                        return Err(refused(format!(
                            "`auto-mode config` leaves this out of {list}: {lost}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// What `program` prints for `args`, or what it said as it failed.
fn said(program: &str, args: &[String], scratch: &Path) -> Result<String, String> {
    let output = Spec::new(program)
        .args(args)
        .env("CODEX_HOME", scratch)
        .env("CLAUDE_CONFIG_DIR", scratch)
        .current_dir(scratch)
        .start(program, Mode::run(Class::Probe))
        .map_err(|error| error.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(stdout);
    }
    let stderr = one_line(&String::from_utf8_lossy(&output.stderr));
    let text = match stderr.is_empty() {
        true => one_line(&stdout),
        false => stderr,
    };
    Err(format!("{text} ({})", output.status))
}

/// Tells the loop's worker which lane table its `{permissions}` go by. The worker reads the file
/// itself: what it holds is not for an argument.
pub(crate) fn hand_over(line: &Line, lanes: &Path, worker: &mut Spec) -> Result<(), Error> {
    if line.permissions.is_some() {
        let lanes = std::path::absolute(lanes).map_err(|e| Error::io(lanes, e))?;
        worker.arg("--permissions").arg(lanes);
    }
    Ok(())
}

/// A harness's command. [`ARGUMENT`] stays in it until the worker's folder is there.
#[derive(Clone)]
pub(crate) struct Line {
    pub(crate) args: Vec<String>,
    pub(crate) permissions: Option<Permissions>,
}

impl Line {
    /// A command a person gave, run as it is.
    pub(crate) fn given(args: Vec<String>) -> Self {
        Self {
            args,
            permissions: None,
        }
    }

    /// The line the loop gave its worker, with the lane table [`hand_over`] named.
    pub(crate) fn handed(
        harness: &str,
        args: Vec<String>,
        lanes: Option<&Path>,
    ) -> Result<Self, Error> {
        match lanes {
            Some(lanes) => Self::configured(harness, args, &File::above(lanes))
                .map_err(|why| Error::Input(why.to_string())),
            None => Ok(Self::given(args)),
        }
    }

    /// The line of `harness` in the settings, whose model and effort are filled in.
    pub(crate) fn configured(
        harness: &str,
        args: Vec<String>,
        file: &Result<File, Error>,
    ) -> Result<Self, Unfilled> {
        if !args.iter().any(|arg| arg == ARGUMENT) {
            return Ok(Self::given(args));
        }
        let harness = harness.to_owned();
        let Some(fill) = filler(&harness) else {
            return Err(Unfilled::Unknown { harness });
        };
        match file {
            Ok(file) => Ok(Self {
                args,
                permissions: Some(fill(file)),
            }),
            Err(why) => Err(Unfilled::File {
                harness,
                why: why.to_string(),
            }),
        }
    }

    /// The command to run in `dir`, with its permissions, and the file its harness reads laid out
    /// there. `checkout` is as for [`Permissions::lay`].
    pub(crate) fn laid(&self, dir: &Path, checkout: bool) -> Result<Vec<String>, Error> {
        let Some(permissions) = &self.permissions else {
            return Ok(self.args.clone());
        };
        // Codex knows the folder by its real path.
        let folder = dir.canonicalize().map_err(|e| Error::io(dir, e))?;
        let filled = permissions.lay(&folder, checkout)?;
        let mut command = Vec::new();
        for arg in &self.args {
            match arg == ARGUMENT {
                true => command.extend_from_slice(&filled),
                false => command.push(arg.clone()),
            }
        }
        Ok(command)
    }

    /// Whether the program the line starts takes its permissions.
    pub(crate) fn check(&self) -> Result<(), Unfit> {
        let Some(permissions) = &self.permissions else {
            return Ok(());
        };
        let name = permissions.program();
        let program = (self.args.iter())
            .find(|arg| Path::new(arg).file_name().is_some_and(|file| file == name))
            .ok_or(Unfit::NoProgram(name))?;
        let scratch =
            tempfile::tempdir().map_err(|e| Unfit::Scratch(Error::io(&std::env::temp_dir(), e)))?;
        permissions.check(program, scratch.path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::git;

    #[test]
    fn the_file_is_above_the_tables_folder_however_its_path_is_written() {
        for (table, folder) in [
            ("/cards/lanes/lanes.toml", "/cards"),
            (
                "/cards/lanes/drafts/../lanes.toml",
                "/cards/lanes/drafts/../..",
            ),
            ("/lanes.toml", ""),
        ] {
            let above = above(Path::new(table)).unwrap_or_default();
            assert_eq!(above, Path::new(folder), "{table}");
        }
    }

    /// A second attempt runs in the folder the first one left.
    #[test]
    fn a_later_start_replaces_claudes_settings_and_only_the_owner_reads_them() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SETTINGS);
        fs::create_dir(dir.path().join(".cm")).unwrap();
        fs::write(&path, "an earlier start's").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let settings = Map::from_iter([("a".to_owned(), json!(1))]);
        let argument = lay_settings(dir.path(), &settings).unwrap();
        assert_eq!(Path::new(&argument), path);
        assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"a":1}"#);
        let mode = path.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let left = fs::read_dir(dir.path().join(".cm")).unwrap().count();
        assert_eq!(left, 1);
    }

    /// A second attempt runs in the folder the first one left.
    #[test]
    fn a_later_start_replaces_cms_rules_and_leaves_git_one_line_to_ignore_them() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]).unwrap();
        let prefix = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
        for look_at in [prefix(&["git", "push"]), prefix(&["example-deploy"])] {
            lay_rules(dir.path(), &[look_at], true).unwrap();
            let seen = git(
                dir.path(),
                &["status", "--porcelain", "--untracked-files=all"],
            );
            assert_eq!(seen.unwrap(), "");
        }
        assert_eq!(
            fs::read_to_string(dir.path().join(RULES)).unwrap(),
            format!("{HEADER}prefix_rule(pattern=[\"example-deploy\"], decision=\"prompt\")\n")
        );
        let ignored = fs::read_to_string(dir.path().join(".git/info/exclude")).unwrap();
        assert_eq!(ignored.matches(RULES).count(), 1, "{ignored}");

        // Another's file, even one Git doesn't track, stays.
        fs::write(dir.path().join(RULES), "# ours\n").unwrap();
        assert!(lay_rules(dir.path(), &[], true).is_err());
        let kept = fs::read_to_string(dir.path().join(RULES)).unwrap();
        assert_eq!(kept, "# ours\n");
    }
}
