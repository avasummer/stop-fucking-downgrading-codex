//! Open an existing session through the same Unix socket that SFDC uses.
use anyhow::{Context, Result, ensure};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::storage::expand_home;

fn codex_binary() -> PathBuf {
    let managed = expand_home("~/.codex/packages/app-server-daemon/current/bin/codex".into());
    std::env::var_os("CODEX_APP_SERVER_BIN")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| managed.is_file().then_some(managed))
        .unwrap_or_else(|| PathBuf::from("codex"))
}

pub(crate) fn client(socket: &Path, id: &str) -> Result<Command> {
    ensure!(
        !id.is_empty()
            && !id.starts_with('-')
            && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'),
        "invalid thread ID"
    );
    // Keep the control socket symlink. The daemon can change its backing file.
    let socket = std::path::absolute(socket)?;
    let address = socket.to_str().context("socket path is not UTF-8")?;
    let mut cmd = Command::new(codex_binary());
    cmd.arg("--remote")
        .arg(format!("unix://{address}"))
        .args(["resume", id]);
    Ok(cmd)
}

#[cfg(target_os = "macos")]
pub(crate) fn open_window(client: &Command) -> Result<bool> {
    const GHOSTTY: &str = "/Applications/Ghostty.app";
    if !Path::new(GHOSTTY).is_dir() || std::env::var("TERM_PROGRAM").as_deref() != Ok("ghostty") {
        return Ok(false);
    }
    let status = Command::new("/usr/bin/open")
        .args(["-na", GHOSTTY, "--args", "-e"])
        .arg(client.get_program())
        .args(client.get_args())
        .status()
        .context("launch Ghostty")?;
    ensure!(status.success(), "Ghostty launch failed ({status})");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_targets_the_selected_socket_and_sends_no_prompt() {
        let cmd = client(Path::new("/tmp/a b/codex.sock"), "thread-42").unwrap();
        assert!(cmd.get_args().eq([
            "--remote",
            "unix:///tmp/a b/codex.sock",
            "resume",
            "thread-42"
        ]));
    }

    #[test]
    fn attach_rejects_flags_and_empty_ids() {
        for id in ["", "--last", "thread\nsecond"] {
            assert!(client(Path::new("/tmp/a.sock"), id).is_err());
        }
    }
}
