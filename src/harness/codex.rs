//! Codex reads global instructions from its home even with --ignore-user-config.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::PathBuf;

use crate::Error;

pub(crate) fn user_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
}

/// One private home per invocation, outside the checkout. Codex takes auth.lock and
/// replaces the resolved target of auth.json on renewal. Keep both at the user's
/// paths, and journals where cm reads them even after this directory is gone.
pub(super) fn agent_home() -> Result<tempfile::TempDir, Error> {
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
    Ok(home)
}
