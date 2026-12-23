use anyhow::{Context, Result, anyhow};
use std::{
    collections::HashMap,
    fs,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::model::{AppConfig, PRODUCT_NAME, PRODUCT_SHORT_NAME, PRODUCT_SLUG, ProbeRecord};

pub(crate) fn config_path() -> PathBuf {
    expand_home(format!("~/.codex/{PRODUCT_SLUG}/config.json"))
}

pub(crate) fn legacy_config_path() -> PathBuf {
    expand_home("~/.codex/codex-fingerprint/config.json".into())
}

pub(crate) fn history_path() -> PathBuf {
    let current = expand_home(format!("~/.codex/{PRODUCT_SLUG}/probes.jsonl"));
    let legacy = expand_home("~/.codex/codex-fingerprint/probes.jsonl".into());
    if !current.exists() && legacy.is_file() {
        if let Some(parent) = current.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::copy(&legacy, &current);
    }
    current
}

pub(crate) fn load_config() -> Result<AppConfig> {
    for path in [config_path(), legacy_config_path()] {
        match fs::read_to_string(&path) {
            Ok(text) => {
                return serde_json::from_str(&text).with_context(|| {
                    format!(
                        "invalid configuration in {} (file left intact)",
                        path.display()
                    )
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        }
    }
    Ok(AppConfig::default())
}

pub(crate) fn save_config(path: &std::path::Path, config: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary_path = path.with_extension(format!("json.tmp-{}", std::process::id()));
    fs::write(&temporary_path, serde_json::to_vec_pretty(config)?)?;
    if let Err(error) = fs::rename(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error.into());
    }
    Ok(())
}

pub(crate) fn expand_home(value: String) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(value)
}

pub(crate) fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

pub(crate) fn truncate(value: &str, max_chars: usize) -> String {
    let compact = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut output = compact.chars().take(max_chars).collect::<String>();
    if compact.chars().count() > max_chars {
        output.push('…');
    }
    output
}

pub(crate) fn audio_fixture_path() -> Result<PathBuf> {
    let configured =
        std::env::var("SFDC_AUDIO_FIXTURE").unwrap_or_else(|_| "assets/test.mp3".into());
    let path = expand_home(configured);
    if !path.is_file() {
        return Err(anyhow!(
            "Astra 6.3 audio fixture does not exist: {}. Set SFDC_AUDIO_FIXTURE to an audio file",
            path.display()
        ));
    }
    Ok(path)
}

pub(crate) fn current_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn timestamp_text(timestamp_ms: u64) -> String {
    let seconds = (timestamp_ms / 1000).to_string();
    Command::new("date")
        .args(["-r", &seconds, "+%Y-%m-%d %H:%M:%S %Z"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| format!("{} ms since epoch", timestamp_ms))
}

pub(crate) fn relative_time(timestamp_ms: u64) -> String {
    if timestamp_ms == 0 {
        return "never".into();
    }
    let now = current_timestamp_ms();
    let seconds = now.saturating_sub(timestamp_ms) / 1000;
    if seconds < 60 {
        format!("{}s ago", seconds)
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86400 {
        format!("{}h{}m ago", seconds / 3600, (seconds % 3600) / 60)
    } else {
        format!("{}d{}h ago", seconds / 86400, (seconds % 86400) / 3600)
    }
}

pub(crate) fn notify_mismatch(message: &str) {
    if cfg!(test) {
        return;
    }
    let message = message
        .chars()
        .filter(|c| !c.is_control())
        .take(500)
        .collect::<String>();
    let mut out = io::stdout().lock();
    let _ = write!(out, "\x07\x1b]9;{PRODUCT_SHORT_NAME}: {message}\x07");
    let _ = out.flush();
    drop(out);
    let escaped = escape_applescript_string(&message);
    let _ = thread::Builder::new().name("notify".into()).spawn(move || {
        let _ = Command::new("osascript")
        .args([
            "-e",
            &format!(
                "display notification \"{}\" with title \"{PRODUCT_SHORT_NAME}\" subtitle \"{PRODUCT_NAME}\" sound name \"Glass\"",
                escaped
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    });
}

pub(crate) fn escape_applescript_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

pub(crate) fn failed_probe_record(parent_thread_id: &str, probe_mode: &str) -> ProbeRecord {
    let completed_at = current_timestamp_ms();
    ProbeRecord {
        parent_thread_id: parent_thread_id.into(),
        fork_thread_id: String::new(),
        probe_turn_id: String::new(),
        challenge_id: String::new(),
        expected_count: 0,
        fork_mode: "prediction".into(),
        request_equivalence: "not_completed".into(),
        duration_ms: 0,
        canary: String::new(),
        output: String::new(),
        probe_mode: probe_mode.into(),
        sample_count: 0,
        fork_thread_ids: Vec::new(),
        probe_turn_ids: Vec::new(),
        canaries: Vec::new(),
        outputs: Vec::new(),
        analysis: None,
        status: "failed".into(),
        timestamp_ms: completed_at,
        timestamp_text: timestamp_text(completed_at),
        fingerprint_kind: "numeric".into(),
        audio_verdict: String::new(),
    }
}

pub(crate) fn schedule_notify_test() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(5));
        notify_mismatch(&format!("Test notification from {PRODUCT_NAME}"));
    });
}

// Read from the end of large JSONL files. Skip oversized, usually binary,
// records without accumulating a full audio or tool payload in memory.
pub(crate) fn newest_lines(
    mut file: impl Read + Seek,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    const BLOCK: usize = 64 * 1024;
    const MAX_LINE: usize = 2 * 1024 * 1024;
    let mut pos = file.seek(SeekFrom::End(0))?;
    let mut buf = vec![0; BLOCK];
    let mut reversed = Vec::new();
    let mut skip = false;
    while pos > 0 {
        let size = pos.min(BLOCK as u64) as usize;
        pos -= size as u64;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut buf[..size])?;
        for byte in buf[..size].iter().rev() {
            if *byte == b'\n' {
                if !skip && !reversed.is_empty() {
                    reversed.reverse();
                    if visit(&reversed) {
                        return Ok(());
                    }
                }
                reversed.clear();
                skip = false;
            } else if reversed.len() == MAX_LINE {
                skip = true;
            } else if !skip {
                reversed.push(*byte);
            }
        }
    }
    if !skip && !reversed.is_empty() {
        reversed.reverse();
        visit(&reversed);
    }
    Ok(())
}

pub(crate) fn latest_probe_for(path: &PathBuf, thread_id: &str) -> Result<Option<ProbeRecord>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut latest = None;
    newest_lines(fs::File::open(path)?, |line| {
        if let Ok(record) = serde_json::from_slice::<ProbeRecord>(line)
            && record.parent_thread_id == thread_id
        {
            latest = Some(record);
            return true;
        }
        false
    })?;
    Ok(latest)
}

pub(crate) fn load_probe_history(path: &PathBuf) -> HashMap<String, ProbeRecord> {
    let mut history = HashMap::new();
    if !path.is_file() {
        return history;
    }
    if let Ok(file) = fs::File::open(path) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if let Ok(record) = serde_json::from_str::<ProbeRecord>(&line) {
                history.insert(record.parent_thread_id.clone(), record);
            }
        }
    }
    history
}

pub(crate) fn persist_probe(path: &PathBuf, record: &ProbeRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    file.lock()?;
    file.write_all(&line)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_reader_handles_split_utf8_and_skips_binary_sized_rows() {
        let long = "常".repeat(65_537);
        let huge = "z".repeat(3 * 1024 * 1024);
        for newline in ["", "\n"] {
            let data = format!("one\n{long}\n{huge}\n\nlast{newline}");
            let mut result = Vec::new();
            newest_lines(io::Cursor::new(data), |line| {
                result.push(String::from_utf8(line.to_vec()).unwrap());
                false
            })
            .unwrap();
            assert_eq!(result, ["last", &long, "one"]);
        }
    }

    #[test]
    fn tail_reader_stops_as_soon_as_enough_messages_arrive() {
        let text = String::from("a\nb\nc\n");
        let mut seen = Vec::new();
        newest_lines(io::Cursor::new(text), |line| {
            seen.push(line[0]);
            seen.len() == 2
        })
        .unwrap();
        assert_eq!(seen, b"cb");
    }

    #[test]
    fn concurrent_history_appends_are_individually_parseable() {
        let path = std::env::temp_dir().join(format!("sfdc-writes-{}.jsonl", std::process::id()));
        let original = failed_probe_record("test", "full");
        thread::scope(|scope| {
            for i in 0..8 {
                let mut record = original.clone();
                record.parent_thread_id = format!("thread-{i}");
                record.output = "音频".repeat(2048);
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..5 {
                        persist_probe(path, &record).unwrap();
                    }
                });
            }
        });
        let history = load_probe_history(&path);
        let lines = fs::read_to_string(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(history.len(), 8);
        assert_eq!(lines.lines().count(), 40);
        for line in lines.lines() {
            serde_json::from_str::<ProbeRecord>(line).unwrap();
        }
    }
}
