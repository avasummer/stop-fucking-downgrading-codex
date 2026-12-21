use anyhow::{Result, anyhow};
use std::{
    collections::HashMap,
    fs,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::Command,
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

pub(crate) fn load_config() -> AppConfig {
    fs::read_to_string(config_path())
        .or_else(|_| fs::read_to_string(legacy_config_path()))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub(crate) fn save_config(config: &AppConfig) -> Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary_path = path.with_extension(format!("json.tmp-{}", std::process::id()));
    fs::write(&temporary_path, serde_json::to_vec_pretty(config)?)?;
    if let Err(error) = fs::rename(&temporary_path, &path) {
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
        std::env::var("SFDC_AUDIO_FIXTURE").unwrap_or_else(|_| "~/Downloads/test.mp3".into());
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
    print!(
        "\x07\x1b]9;{PRODUCT_SHORT_NAME}: {}\x07",
        message.replace('\u{7}', "")
    );
    let _ = io::stdout().flush();
    let escaped = escape_applescript_string(message);
    let _ = Command::new("osascript")
        .args([
            "-e",
            &format!(
                "display notification \"{}\" with title \"{PRODUCT_SHORT_NAME}\" subtitle \"{PRODUCT_NAME}\" sound name \"Glass\"",
                escaped
            ),
        ])
        .spawn();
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
pub(crate) fn latest_probe_for(path: &PathBuf, thread_id: &str) -> Result<Option<ProbeRecord>> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut latest = None;
    for line in BufReader::new(fs::File::open(path)?).lines() {
        let line = line?;
        if let Ok(record) = serde_json::from_str::<ProbeRecord>(&line)
            && record.parent_thread_id == thread_id
        {
            latest = Some(record);
        }
    }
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
    serde_json::to_writer(&mut file, record)?;
    file.write_all(b"\n")?;
    Ok(())
}
