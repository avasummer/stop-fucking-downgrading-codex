use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    model::ThreadInfo,
    operations::ProbeCancel,
    storage::{expand_home, short_id},
};

pub(crate) struct SnapshotServer {
    pub(crate) root: PathBuf,
    pub(crate) socket_path: PathBuf,
    pub(crate) rollout_path: PathBuf,
    pub(crate) child: Child,
}

impl SnapshotServer {
    pub(crate) fn start(parent: &ThreadInfo, cancel: &ProbeCancel) -> Result<Self> {
        cancel.check()?;
        let codex_home = expand_home("~/.codex".into());
        let sessions_root = codex_home.join("sessions");
        let source_rollout = parent
            .path
            .clone()
            .filter(|path| path.starts_with(&sessions_root) && path.is_file())
            .or_else(|| find_latest_rollout_path(&codex_home, &parent.id).ok())
            .ok_or_else(|| {
                anyhow!(
                    "cannot find persisted rollout for thread {}",
                    short_id(&parent.id)
                )
            })?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // macOS limits AF_UNIX socket paths to a short fixed length. The
        // default temp directory under /var/folders/... can consume most of
        // that budget before the socket name is appended.
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!(
            "/tmp/sfdc-{}-{stamp}-{sequence}",
            std::process::id()
        ));
        let relative = source_rollout
            .strip_prefix(&sessions_root)
            .context("rollout is outside Codex sessions")?;
        let rollout_path = snapshot_path(&root, relative);
        let socket_path = root.join("app-server.sock");
        let mut child: Option<Child> = None;
        // Never copy credentials or history into a pre-existing directory.
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let result = (|| -> Result<Self> {
            copy_rollout_lineage(&codex_home, &root, source_rollout.clone())?;

            cancel.check()?;
            let config = codex_home.join("config.toml");
            if config.exists() {
                fs::copy(config, root.join("config.toml"))?;
            }
            let catalog = codex_home.join("cc-switch-model-catalog.json");
            if catalog.exists() {
                fs::copy(catalog, root.join("cc-switch-model-catalog.json"))?;
            }

            let codex_bin = std::env::var_os("CODEX_APP_SERVER_BIN")
                .map(PathBuf::from)
                .filter(|path| path.exists())
                .or_else(|| {
                    let path = codex_home.join("packages/app-server-daemon/current/bin/codex");
                    path.exists().then_some(path)
                })
                .unwrap_or_else(|| PathBuf::from("codex"));
            child = Some(
                Command::new(codex_bin)
                    .arg("app-server")
                    .arg("--listen")
                    .arg(format!("unix://{}", socket_path.display()))
                    .env("CODEX_HOME", &root)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .context("start snapshot Codex app-server")?,
            );

            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                cancel.check()?;
                if socket_path.exists() {
                    return Ok(Self {
                        root: root.clone(),
                        socket_path: socket_path.clone(),
                        rollout_path: rollout_path.clone(),
                        child: child.take().context("snapshot child disappeared")?,
                    });
                }
                if let Some(process) = child.as_mut()
                    && let Some(status) = process.try_wait()?
                {
                    return Err(anyhow!(
                        "snapshot app-server exited before creating its socket: {status}"
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(anyhow!("snapshot app-server did not create its socket"))
        })();
        if result.is_err() {
            if let Some(mut process) = child {
                let _ = process.kill();
                let _ = process.wait();
            }
            let _ = fs::remove_dir_all(&root);
        }
        result
    }
}

impl Drop for SnapshotServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn find_latest_rollout_path(codex_home: &Path, thread_id: &str) -> Result<PathBuf> {
    let root = codex_home.join("sessions");
    let mut pending = vec![root];
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !name.contains(thread_id) || !name.ends_with(".jsonl") {
                continue;
            }
            let modified = entry.metadata()?.modified().unwrap_or(UNIX_EPOCH);
            if best.as_ref().is_none_or(|(current, _)| modified > *current) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path).ok_or_else(|| {
        anyhow!(
            "cannot find persisted rollout for thread {}",
            short_id(thread_id)
        )
    })
}

fn snapshot_path(root: &Path, relative: &Path) -> PathBuf {
    let mut path = root.join("sessions").join(relative);
    if path.extension().is_some_and(|ext| ext == "zst") {
        path.set_extension("");
    }
    path
}

pub(crate) fn copy_rollout_lineage(
    codex_home: &Path,
    snapshot_root: &Path,
    initial: PathBuf,
) -> Result<()> {
    let sessions_root = codex_home.join("sessions");
    let mut pending = vec![initial];
    let mut copied = std::collections::HashSet::new();

    while let Some(source) = pending.pop() {
        let source = fs::canonicalize(source)?;
        if !copied.insert(source.clone()) {
            continue;
        }

        let relative = source
            .strip_prefix(&sessions_root)
            .context("rollout lineage is outside Codex sessions")?;
        let destination = snapshot_path(snapshot_root, relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        if source.extension().is_some_and(|ext| ext == "zst") {
            zstd::stream::copy_decode(fs::File::open(&source)?, fs::File::create(&destination)?)
                .with_context(|| format!("decompress rollout {}", source.display()))?;
        } else {
            fs::copy(&source, &destination)?;
        }

        if let Some(source_thread_id) = history_base_thread_id(&destination)? {
            let source_rollout = find_lineage_rollout_path(codex_home, &source_thread_id)?;
            pending.push(source_rollout);
        }
    }

    Ok(())
}

pub(crate) fn history_base_thread_id(path: &Path) -> Result<Option<String>> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    reader.read_line(&mut first_line)?;
    if first_line.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&first_line)
        .with_context(|| format!("parse rollout metadata in {}", path.display()))?;
    Ok(value
        .pointer("/payload/history_base/thread_id")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

pub(crate) fn find_lineage_rollout_path(codex_home: &Path, thread_id: &str) -> Result<PathBuf> {
    let root = codex_home.join("sessions");
    let suffix = format!("{thread_id}.jsonl");
    let mut pending = vec![root];
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !name.strip_suffix(".zst").unwrap_or(name).ends_with(&suffix) {
                continue;
            }
            let modified = entry.metadata()?.modified().unwrap_or(UNIX_EPOCH);
            if best.as_ref().is_none_or(|(current, _)| modified > *current) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path).ok_or_else(|| {
        anyhow!(
            "cannot find source rollout for paginated history thread {}",
            short_id(thread_id)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_history_keeps_following_exact_thread_ids() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let sessions = home.join("sessions");
        fs::create_dir(&sessions)?;
        let initial = sessions.join("current.jsonl");
        fs::write(
            &initial,
            r#"{"payload":{"history_base":{"thread_id":"parent"}}}"#,
        )?;
        let parent = br#"{"payload":{"history_base":{"thread_id":"base"}}}"#;
        let compressed = sessions.join("rollout-original_parent.jsonl.zst");
        fs::write(&compressed, zstd::encode_all(&parent[..], 1)?)?;
        fs::write(sessions.join("rollout-parent_other.jsonl"), "wrong")?;
        fs::write(
            sessions.join("base.jsonl.zst"),
            zstd::encode_all(&b"{}"[..], 1)?,
        )?;
        let snapshot = home.join("snapshot");
        copy_rollout_lineage(&home, &snapshot, initial)?;
        assert_eq!(
            fs::read(snapshot.join("sessions/rollout-original_parent.jsonl"))?,
            parent
        );
        assert_eq!(fs::read(snapshot.join("sessions/base.jsonl"))?, b"{}");
        assert!(compressed.exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires a local Codex thread and app-server"]
    fn resume_local_snapshot() -> Result<()> {
        use crate::rpc::{initialize, rpc, ws_connect};
        let parent = ThreadInfo {
            id: std::env::var("SFDC_TEST_THREAD")?,
            ..Default::default()
        };
        let snapshot = SnapshotServer::start(&parent, &ProbeCancel::default())?;
        let mut socket = ws_connect(&snapshot.socket_path)?;
        initialize(&mut socket)?;
        let response = rpc(
            &mut socket,
            2,
            "thread/resume",
            serde_json::json!({
                "threadId": parent.id, "path": snapshot.rollout_path, "excludeTurns": true
            }),
        )?;
        assert_eq!(response["thread"]["id"], parent.id);
        Ok(())
    }
}
