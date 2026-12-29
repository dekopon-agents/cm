//! Codex reads global instructions from its home even with --ignore-user-config.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::Error;
use crate::spawn::Spec;

pub(crate) fn user_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
}

pub(super) struct AgentHome {
    home: tempfile::TempDir,
    sessions: PathBuf,
    index: PathBuf,
}

/// One private home per invocation, outside the checkout. Codex takes auth.lock and
/// replaces the resolved target of auth.json on renewal. Keep both at the user's
/// paths, and journals where cm reads them even after this directory is gone.
pub(super) fn agent_home(command: &mut Spec, dir: &Path) -> Result<AgentHome, Error> {
    let user = user_home().ok_or_else(|| {
        Error::Input("set CODEX_HOME or HOME so the agent can use the Codex login".into())
    })?;
    let user = std::path::absolute(&user).map_err(|e| Error::io(&user, e))?;
    let sessions = user.join("sessions");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&sessions)
        .map_err(|e| Error::io(&sessions, e))?;
    // Codex refuses to install its command helpers under the system temp directory.
    let home = tempfile::Builder::new()
        .prefix(".cm-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&user)
        .map_err(|e| Error::io(&user, e))?;
    let link = |name: &str| {
        let path = home.path().join(name);
        symlink(user.join(name), &path).map_err(|e| Error::io(&path, e))
    };
    for name in ["auth.json", "auth.lock", "sessions"] {
        link(name)?;
    }
    // Keep skills, rules and the same config and profiles the trace relay sees.
    // Neither AGENTS.md nor AGENTS.override.md belongs in the agent's home.
    for entry in fs::read_dir(&user).map_err(|e| Error::io(&user, e))? {
        let name = entry.map_err(|e| Error::io(&user, e))?.file_name();
        if let Some(name) = name.to_str()
            && (matches!(name, "skills" | "rules" | "config.toml")
                || name.ends_with(".config.toml"))
        {
            link(name)?;
        }
    }
    let database = match std::env::var_os("CODEX_SQLITE_HOME") {
        Some(path) if !path.is_empty() => dir.join(path),
        _ => {
            command.env("CODEX_SQLITE_HOME", &user);
            user
        }
    };
    command.env("CODEX_HOME", home.path());
    Ok(AgentHome {
        home,
        sessions,
        index: database.join("state_5.sqlite"),
    })
}

impl AgentHome {
    // Codex 0.177.4 indexes journals through the sessions link, even on backfill.
    // Once the link disappears, resume by ID fails. Only replace this launch's
    // prefix in the known index format, leaving concurrent launches alone.
    fn keep_journal_paths(&self) -> Result<(), Error> {
        let index = &self.index;
        if !index.try_exists().map_err(|e| Error::io(index, e))? {
            return Ok(());
        }
        let home = self.home.path();
        let home = home.canonicalize().map_err(|e| Error::io(home, e))?;
        let prefix = format!("{}/sessions/", home.display());
        let target = format!("{}/", self.sessions.display());
        let failure = |e| Error::io(index, std::io::Error::other(e));
        let db = Connection::open_with_flags(index, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(failure)?;
        db.execute(
            "UPDATE threads SET rollout_path = ?2 || substr(rollout_path, length(?1) + 1)
             WHERE substr(rollout_path, 1, length(?1)) = ?1",
            [prefix, target],
        )
        .map_err(failure)?;
        Ok(())
    }
}

impl Drop for AgentHome {
    fn drop(&mut self) {
        if let Err(error) = self.keep_journal_paths() {
            eprintln!("cm: could not keep Codex session paths usable after cleanup: {error}");
        }
    }
}
