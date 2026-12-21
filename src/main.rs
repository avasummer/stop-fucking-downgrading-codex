use anyhow::{Context, Result, anyhow};
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use lmfpd::{Analysis, Detector, LoadOptions, Output, generate_challenges};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tungstenite::{Message, WebSocket, protocol::Role};

const PRODUCT_NAME: &str = "Stop Fucking Downgrading Codex";
const PRODUCT_SHORT_NAME: &str = "SFDC";
const PRODUCT_SLUG: &str = "stop-fucking-downgrading-codex";

#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Args {
    #[arg(
        long,
        default_value = "~/.codex/app-server-control/app-server-control.sock"
    )]
    socket: String,
    #[arg(long, default_value_t = 20)]
    session_limit: usize,
    #[arg(long, help = "Add and preselect an explicit parent thread ID")]
    thread: Option<String>,
    #[arg(long, help = "Monitoring probe interval in seconds")]
    interval_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct ThreadInfo {
    id: String,
    #[serde(default)]
    preview: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default, rename = "parentThreadId")]
    parent_thread_id: Option<String>,
    #[serde(default, rename = "forkedFromId")]
    forked_from_id: Option<String>,
    #[serde(default, rename = "attachedToThreadId")]
    attached_to_thread_id: Option<String>,
    #[serde(default)]
    ephemeral: bool,
}

#[derive(Debug, Deserialize)]
struct ThreadListResponse {
    data: Vec<ThreadInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProbeRecord {
    parent_thread_id: String,
    fork_thread_id: String,
    probe_turn_id: String,
    challenge_id: String,
    expected_count: u64,
    fork_mode: String,
    request_equivalence: String,
    duration_ms: u128,
    canary: String,
    output: String,
    #[serde(default)]
    probe_mode: String,
    #[serde(default)]
    sample_count: usize,
    #[serde(default)]
    fork_thread_ids: Vec<String>,
    #[serde(default)]
    probe_turn_ids: Vec<String>,
    #[serde(default)]
    canaries: Vec<String>,
    #[serde(default)]
    outputs: Vec<String>,
    analysis: Option<Analysis>,
    status: String,
    #[serde(default)]
    timestamp_ms: u64,
    #[serde(default)]
    timestamp_text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProbePlan {
    samples: usize,
    strict: bool,
    label: &'static str,
}

impl ProbePlan {
    fn partial(samples: usize) -> Self {
        Self {
            samples: samples.clamp(1, 3),
            strict: false,
            label: "partial",
        }
    }

    fn full() -> Self {
        Self {
            samples: 3,
            strict: true,
            label: "full",
        }
    }

    fn auto(samples: usize) -> Self {
        Self {
            samples: samples.clamp(1, 3),
            strict: samples >= 3,
            label: "auto",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
enum MismatchAction {
    #[serde(rename = "notify")]
    #[default]
    Notify,
    #[serde(rename = "fork_continue_todo")]
    ForkContinueTodo,
}

impl MismatchAction {
    fn label(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::ForkContinueTodo => "fork + continue + abort original (TODO)",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Notify => Self::ForkContinueTodo,
            Self::ForkContinueTodo => Self::Notify,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppConfig {
    #[serde(default = "default_partial_samples")]
    partial_samples: usize,
    #[serde(default = "default_auto_samples")]
    auto_samples: usize,
    #[serde(default = "default_auto_interval_secs")]
    auto_interval_secs: u64,
    #[serde(default)]
    mismatch_action: MismatchAction,
    #[serde(default)]
    resident: bool,
    #[serde(default)]
    monitored_thread_ids: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            partial_samples: default_partial_samples(),
            auto_samples: default_auto_samples(),
            auto_interval_secs: default_auto_interval_secs(),
            mismatch_action: MismatchAction::Notify,
            resident: false,
            monitored_thread_ids: Vec::new(),
        }
    }
}

fn default_partial_samples() -> usize {
    1
}

fn default_auto_samples() -> usize {
    1
}

fn default_auto_interval_secs() -> u64 {
    900
}

fn config_path() -> PathBuf {
    expand_home(format!("~/.codex/{PRODUCT_SLUG}/config.json"))
}

fn legacy_config_path() -> PathBuf {
    expand_home("~/.codex/codex-fingerprint/config.json".into())
}

fn history_path() -> PathBuf {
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

fn load_config() -> AppConfig {
    fs::read_to_string(config_path())
        .or_else(|_| fs::read_to_string(legacy_config_path()))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn save_config(config: &AppConfig) -> Result<()> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeStage {
    Idle,
    Loading,
    Preparing,
    Compacting,
    Forking,
    Requesting,
    Sampling,
    Verifying,
    Completed,
    Failed,
}

impl ProbeStage {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "waiting",
            Self::Loading => "loading",
            Self::Preparing => "preparing",
            Self::Compacting => "compacting",
            Self::Forking => "forking",
            Self::Requesting => "requesting",
            Self::Sampling => "sampling",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
struct ProbeProgress {
    parent_thread_id: String,
    stage: ProbeStage,
    current: usize,
    total: usize,
    number_count: usize,
    output_chars: usize,
    stream_line: String,
    message: String,
}

#[derive(Debug, Clone)]
struct PreviewMessage {
    role: String,
    text: String,
}

#[derive(Debug)]
struct PreviewData {
    messages: Vec<PreviewMessage>,
    recent_probe: Option<ProbeRecord>,
}

#[derive(Debug, Clone, Copy)]
struct SessionRow {
    thread_index: usize,
    depth: usize,
    is_child: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPane {
    Monitoring,
    Sessions,
}

#[derive(Debug)]
enum UiEvent {
    Threads(Result<Vec<ThreadInfo>, String>),
    Preview {
        thread_id: String,
        result: Result<PreviewData, String>,
    },
    Progress(ProbeProgress),
    Probe {
        parent_thread_id: String,
        result: Result<ProbeRecord, String>,
    },
}

struct App {
    socket: PathBuf,
    session_limit: usize,
    explicit_thread: Option<String>,
    config: AppConfig,
    interval: Duration,
    history_path: PathBuf,
    threads: Vec<ThreadInfo>,
    selected_row: usize,
    monitoring_selected: usize,
    focus_pane: FocusPane,
    parent: Option<ThreadInfo>,
    last_probe: Option<ProbeRecord>,
    recent_probe: Option<ProbeRecord>,
    probe_history: HashMap<String, ProbeRecord>,
    preview_thread_id: Option<String>,
    preview_messages: Vec<PreviewMessage>,
    preview_loading: bool,
    status: String,
    busy: bool,
    stage: ProbeStage,
    progress_current: usize,
    progress_total: usize,
    progress_numbers: usize,
    progress_output_chars: usize,
    progress_stream: String,
    progress_message: String,
    progress_started: Option<Instant>,
    spinner: usize,
    probe_plan: ProbePlan,
    auto_probe: bool,
    next_probe: Option<Instant>,
    auto_cursor: usize,
    active_probe_ids: HashSet<String>,
    monitor_retries: HashMap<String, (usize, Instant)>,
    config_open: bool,
    config_cursor: usize,
    quit_prompt: bool,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
}

impl App {
    fn new(args: Args) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut config = load_config();
        config.partial_samples = config.partial_samples.clamp(1, 3);
        config.auto_samples = config.auto_samples.clamp(1, 3);
        if let Some(interval_secs) = args.interval_secs {
            config.auto_interval_secs = interval_secs.max(1);
        }
        let interval = Duration::from_secs(config.auto_interval_secs.max(1));
        let has_monitoring = !config.monitored_thread_ids.is_empty();
        let history_path = history_path();
        Self {
            socket: expand_home(args.socket),
            session_limit: args.session_limit,
            explicit_thread: args.thread,
            config: config.clone(),
            interval,
            history_path: history_path.clone(),
            threads: Vec::new(),
            selected_row: 0,
            monitoring_selected: 0,
            focus_pane: FocusPane::Sessions,
            parent: None,
            last_probe: None,
            recent_probe: None,
            probe_history: load_probe_history(&history_path),
            preview_thread_id: None,
            preview_messages: Vec::new(),
            preview_loading: false,
            status: "Connecting to Codex app-server".into(),
            busy: false,
            stage: ProbeStage::Loading,
            progress_current: 0,
            progress_total: 0,
            progress_numbers: 0,
            progress_output_chars: 0,
            progress_stream: String::new(),
            progress_message: String::new(),
            progress_started: None,
            spinner: 0,
            probe_plan: ProbePlan::partial(config.partial_samples),
            auto_probe: has_monitoring,
            next_probe: has_monitoring.then(Instant::now),
            auto_cursor: 0,
            active_probe_ids: HashSet::new(),
            monitor_retries: HashMap::new(),
            config_open: false,
            config_cursor: 0,
            quit_prompt: false,
            tx,
            rx,
        }
    }

    fn start_reload(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.stage = ProbeStage::Loading;
        self.progress_message = "loading session index".into();
        self.status = "Loading Codex sessions".into();
        let socket = self.socket.clone();
        let limit = self.session_limit;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = load_threads(&socket, limit).map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Threads(result));
        });
    }

    fn start_probe(&mut self, plan: ProbePlan) {
        let Some(parent) = self.parent.clone() else {
            self.status = "Select a parent session first".into();
            return;
        };
        if self.active_probe_ids.contains(&parent.id) {
            self.status = format!("Probe already running for {}", short_id(&parent.id));
            return;
        }
        let parent_thread_id = parent.id.clone();
        self.active_probe_ids.insert(parent_thread_id.clone());
        self.probe_plan = plan;
        self.busy = true;
        self.stage = ProbeStage::Preparing;
        self.progress_current = 0;
        self.progress_total = plan.samples;
        self.progress_numbers = 0;
        self.progress_output_chars = 0;
        self.progress_stream.clear();
        self.progress_message = format!("preparing {} probe", plan.label);
        self.progress_started = Some(Instant::now());
        self.status = format!("{} probe · {}", plan.label, short_id(&parent.id));
        let socket = self.socket.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = run_probe(&socket, &parent, plan, &tx).map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Probe {
                parent_thread_id,
                result,
            });
        });
    }

    fn maybe_start_auto_probe(&mut self) {
        if self.config.monitored_thread_ids.is_empty() {
            return;
        }
        self.monitor_retries
            .retain(|thread_id, _| self.config.monitored_thread_ids.contains(thread_id));
        let retry_id = self
            .monitor_retries
            .iter()
            .find(|(_, (_, deadline))| Instant::now() >= *deadline)
            .map(|(thread_id, _)| thread_id.clone());
        if let Some(retry_id) = retry_id
            && !self.active_probe_ids.contains(&retry_id)
        {
            if let Some(thread) = self
                .threads
                .iter()
                .find(|thread| thread.id == retry_id)
                .cloned()
            {
                self.parent = Some(thread);
                self.monitor_retries.remove(&retry_id);
                self.start_probe(ProbePlan::auto(self.config.auto_samples));
            }
            return;
        }
        if self
            .next_probe
            .is_none_or(|deadline| Instant::now() < deadline)
        {
            return;
        }
        let ids = &self.config.monitored_thread_ids;
        let thread_id = ids[self.auto_cursor % ids.len()].clone();
        self.auto_cursor = self.auto_cursor.wrapping_add(1);
        if let Some(thread) = self
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .cloned()
        {
            if self.active_probe_ids.contains(&thread_id) {
                self.next_probe = Some(Instant::now() + Duration::from_secs(1));
                return;
            }
            self.parent = Some(thread);
            self.next_probe = None;
            self.monitor_retries.remove(&thread_id);
            self.start_probe(ProbePlan::auto(self.config.auto_samples));
        } else {
            self.next_probe = Some(Instant::now() + self.interval);
            self.status = format!(
                "Monitoring session {} is not in the current session list",
                short_id(&thread_id)
            );
        }
    }

    fn spinner_tick(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
    }

    fn session_rows(&self) -> Vec<SessionRow> {
        build_session_rows(&self.threads, &self.config.monitored_thread_ids)
    }

    fn monitoring_threads(&self) -> Vec<ThreadInfo> {
        self.config
            .monitored_thread_ids
            .iter()
            .map(|id| {
                self.threads
                    .iter()
                    .find(|thread| &thread.id == id)
                    .cloned()
                    .unwrap_or_else(|| ThreadInfo {
                        id: id.clone(),
                        preview: "not loaded".into(),
                        name: Some("Monitoring session".into()),
                        model: None,
                        path: None,
                        parent_thread_id: None,
                        forked_from_id: None,
                        attached_to_thread_id: None,
                        ephemeral: false,
                    })
            })
            .collect()
    }

    fn toggle_monitoring(&mut self) {
        let selected_id = match self.focus_pane {
            FocusPane::Sessions => self.selected_thread().map(|thread| thread.id.clone()),
            FocusPane::Monitoring => self
                .config
                .monitored_thread_ids
                .get(self.monitoring_selected)
                .cloned(),
        };
        let Some(selected_id) = selected_id else {
            return;
        };
        if let Some(index) = self
            .config
            .monitored_thread_ids
            .iter()
            .position(|id| id == &selected_id)
        {
            self.config.monitored_thread_ids.remove(index);
            self.monitor_retries.remove(&selected_id);
            self.status = format!("Removed {} from Monitoring", short_id(&selected_id));
        } else {
            self.config.monitored_thread_ids.push(selected_id.clone());
            self.status = format!("Added {} to Monitoring", short_id(&selected_id));
        }
        self.auto_probe = !self.config.monitored_thread_ids.is_empty();
        self.next_probe = self.auto_probe.then(Instant::now);
        let _ = save_config(&self.config);
        self.selected_row = self
            .selected_row
            .min(self.session_rows().len().saturating_sub(1));
        self.monitoring_selected = self
            .monitoring_selected
            .min(self.monitoring_threads().len().saturating_sub(1));
    }

    fn save_config_status(&mut self) {
        self.interval = Duration::from_secs(self.config.auto_interval_secs.max(1));
        match save_config(&self.config) {
            Ok(()) => self.status = "Configuration saved".into(),
            Err(error) => self.status = format!("Configuration save failed: {error:#}"),
        }
    }

    fn selected_thread(&self) -> Option<&ThreadInfo> {
        match self.focus_pane {
            FocusPane::Sessions => self
                .session_rows()
                .get(self.selected_row)
                .and_then(|row| self.threads.get(row.thread_index)),
            FocusPane::Monitoring => self
                .config
                .monitored_thread_ids
                .get(self.monitoring_selected)
                .and_then(|id| self.threads.iter().find(|thread| &thread.id == id)),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let row_count = match self.focus_pane {
            FocusPane::Sessions => self.session_rows().len(),
            FocusPane::Monitoring => self.monitoring_threads().len(),
        };
        if row_count == 0 {
            match self.focus_pane {
                FocusPane::Sessions => self.selected_row = 0,
                FocusPane::Monitoring => self.monitoring_selected = 0,
            }
            return;
        }
        match self.focus_pane {
            FocusPane::Sessions => {
                let current = self.selected_row as isize;
                self.selected_row = current
                    .saturating_add(delta)
                    .clamp(0, row_count.saturating_sub(1) as isize)
                    as usize;
            }
            FocusPane::Monitoring => {
                let current = self.monitoring_selected as isize;
                self.monitoring_selected = current
                    .saturating_add(delta)
                    .clamp(0, row_count.saturating_sub(1) as isize)
                    as usize;
            }
        }
    }

    fn ensure_preview(&mut self) {
        let Some(thread) = self.selected_thread().cloned() else {
            return;
        };
        if self.preview_thread_id.as_deref() == Some(thread.id.as_str()) {
            return;
        }
        self.preview_thread_id = Some(thread.id.clone());
        self.preview_messages.clear();
        self.recent_probe = None;
        self.preview_loading = true;
        let history_path = self.history_path.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = load_preview(&thread, &history_path).map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Preview {
                thread_id: thread.id,
                result,
            });
        });
    }

    fn poll_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Threads(result) => {
                    self.busy = false;
                    self.stage = ProbeStage::Idle;
                    match result {
                        Ok(threads) => {
                            self.threads = threads;
                            if let Some(thread_id) = &self.explicit_thread {
                                let explicit_index = if let Some(index) =
                                    self.threads.iter().position(|item| &item.id == thread_id)
                                {
                                    index
                                } else {
                                    self.threads.insert(
                                        0,
                                        ThreadInfo {
                                            id: thread_id.clone(),
                                            preview: "Explicit parent thread".into(),
                                            name: Some("Explicit parent thread".into()),
                                            model: None,
                                            path: None,
                                            parent_thread_id: None,
                                            forked_from_id: None,
                                            attached_to_thread_id: None,
                                            ephemeral: false,
                                        },
                                    );
                                    0
                                };
                                self.parent = self.threads.get(explicit_index).cloned();
                            }
                            let rows = self.session_rows();
                            if let Some(thread_id) = &self.explicit_thread {
                                if let Some(row) = rows.iter().position(|row| {
                                    self.threads
                                        .get(row.thread_index)
                                        .is_some_and(|thread| &thread.id == thread_id)
                                }) {
                                    self.selected_row = row;
                                }
                            } else if self.selected_row >= rows.len() {
                                self.selected_row = rows.len().saturating_sub(1);
                            }
                            self.status = format!("{} sessions loaded", self.threads.len());
                        }
                        Err(error) => {
                            self.stage = ProbeStage::Failed;
                            self.status = error;
                        }
                    }
                }
                UiEvent::Preview { thread_id, result } => {
                    if self.preview_thread_id.as_deref() != Some(thread_id.as_str()) {
                        continue;
                    }
                    self.preview_loading = false;
                    match result {
                        Ok(data) => {
                            self.preview_messages = data.messages;
                            self.recent_probe = data.recent_probe;
                        }
                        Err(error) => self.status = format!("Preview: {error}"),
                    }
                }
                UiEvent::Progress(progress) => {
                    self.stage = progress.stage;
                    self.progress_current = progress.current;
                    self.progress_total = progress.total;
                    self.progress_numbers = progress.number_count;
                    self.progress_output_chars = progress.output_chars;
                    self.progress_stream = progress.stream_line;
                    self.progress_message = format!(
                        "{} · {}",
                        short_id(&progress.parent_thread_id),
                        progress.message
                    );
                }
                UiEvent::Probe {
                    parent_thread_id,
                    result,
                } => {
                    self.active_probe_ids.remove(&parent_thread_id);
                    self.busy = !self.active_probe_ids.is_empty();
                    match result {
                        Ok(record) => {
                            self.stage = ProbeStage::Completed;
                            self.status = format!(
                                "Probe completed {}: {}",
                                short_id(&parent_thread_id),
                                record.status
                            );
                            let _ = persist_probe(&self.history_path, &record);
                            self.probe_history
                                .insert(record.parent_thread_id.clone(), record.clone());
                            self.last_probe = Some(record.clone());
                            self.recent_probe = Some(record.clone());
                            if self
                                .config
                                .monitored_thread_ids
                                .contains(&record.parent_thread_id)
                                && !self.probe_matches_expected(&record)
                            {
                                self.handle_auto_mismatch(&record);
                            }
                            if self
                                .config
                                .monitored_thread_ids
                                .contains(&record.parent_thread_id)
                            {
                                self.monitor_retries.remove(&record.parent_thread_id);
                                self.next_probe = Some(Instant::now() + self.interval);
                            }
                        }
                        Err(error) => {
                            self.stage = ProbeStage::Failed;
                            if self.config.monitored_thread_ids.contains(&parent_thread_id) {
                                let entry = self
                                    .monitor_retries
                                    .entry(parent_thread_id.clone())
                                    .or_insert((1, Instant::now()));
                                if entry.0 < 3 {
                                    entry.0 += 1;
                                    entry.1 = Instant::now() + Duration::from_secs(1);
                                    self.status = format!(
                                        "Monitoring sample failed · retry {}/3 · {}",
                                        entry.0,
                                        short_id(&parent_thread_id)
                                    );
                                } else {
                                    let record = failed_probe_record(
                                        &parent_thread_id,
                                        self.probe_plan.label,
                                    );
                                    let _ = persist_probe(&self.history_path, &record);
                                    self.probe_history
                                        .insert(parent_thread_id.clone(), record.clone());
                                    self.last_probe = Some(record.clone());
                                    self.recent_probe = Some(record);
                                    self.monitor_retries.remove(&parent_thread_id);
                                    self.next_probe = Some(Instant::now() + self.interval);
                                    self.status = format!(
                                        "MONITORING FAILED after 3 attempts · {}",
                                        short_id(&parent_thread_id)
                                    );
                                    notify_mismatch(&format!(
                                        "Monitoring failed after 3 attempts for {}: {}",
                                        short_id(&parent_thread_id),
                                        error
                                    ));
                                }
                            } else {
                                self.status = error;
                            }
                        }
                    }
                }
            }
        }
    }

    fn select_parent(&mut self) {
        if let Some(thread) = self.selected_thread().cloned() {
            self.parent = Some(thread.clone());
            self.status = format!("Parent selected: {}", short_id(&thread.id));
        }
    }

    fn probe_matches_expected(&self, record: &ProbeRecord) -> bool {
        let Some(parent) = self
            .threads
            .iter()
            .find(|thread| thread.id == record.parent_thread_id)
        else {
            return true;
        };
        let Some(analysis) = &record.analysis else {
            return false;
        };
        let expected = parent
            .model
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        analysis
            .prediction_name
            .to_ascii_lowercase()
            .contains(&expected)
            || expected.contains(&analysis.prediction_name.to_ascii_lowercase())
    }

    fn handle_auto_mismatch(&mut self, record: &ProbeRecord) {
        let detail = record
            .analysis
            .as_ref()
            .map(|analysis| analysis.prediction_name.as_str())
            .unwrap_or("unscored");
        match self.config.mismatch_action {
            MismatchAction::Notify => {
                notify_mismatch(&format!("Fingerprint mismatch detected: {detail}"));
                self.status = format!("MONITORING MISMATCH · notified · {detail}");
            }
            MismatchAction::ForkContinueTodo => {
                notify_mismatch(&format!(
                    "MONITORING MISMATCH · fork continue TODO · {detail}"
                ));
                self.status = format!("MONITORING MISMATCH · fork continue TODO · {detail}");
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitMode {
    Close,
    Background,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut app = App::new(args);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    app.start_reload();
    let result = run_tui(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    let exit_mode = result?;
    app.config.resident = exit_mode == ExitMode::Background;
    save_config(&app.config)?;
    if exit_mode == ExitMode::Background {
        eprintln!(
            "{PRODUCT_NAME} is resident in the background. Monitored sessions remain active."
        );
        run_background(&mut app)?;
    }
    Ok(())
}

fn run_tui(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> Result<ExitMode> {
    loop {
        app.spinner_tick();
        app.poll_events();
        app.ensure_preview();
        app.maybe_start_auto_probe();
        terminal.draw(|frame| draw(frame, app))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if app.config_open && handle_config_key(app, key.code) {
                continue;
            }
            if app.quit_prompt {
                match key.code {
                    KeyCode::Char('b') => return Ok(ExitMode::Background),
                    KeyCode::Char('x') => return Ok(ExitMode::Close),
                    KeyCode::Esc => app.quit_prompt = false,
                    _ => {}
                }
                continue;
            }
            match key.code {
                KeyCode::Char('q') => app.quit_prompt = true,
                KeyCode::Esc => app.config_open = false,
                KeyCode::Down | KeyCode::Char('j') => {
                    app.move_selection(1);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    app.move_selection(-1);
                }
                KeyCode::Left => app.focus_pane = FocusPane::Monitoring,
                KeyCode::Right => app.focus_pane = FocusPane::Sessions,
                KeyCode::Enter => app.select_parent(),
                KeyCode::Char('r') => app.start_reload(),
                KeyCode::Char('p') => {
                    app.start_probe(ProbePlan::partial(app.config.partial_samples))
                }
                KeyCode::Char('P') => app.start_probe(ProbePlan::full()),
                KeyCode::Char('m') => app.toggle_monitoring(),
                KeyCode::Char('c') => app.config_open = true,
                _ => {}
            }
        }
    }
}

fn run_background(app: &mut App) -> Result<()> {
    app.next_probe = Some(Instant::now());
    loop {
        app.poll_events();
        app.maybe_start_auto_probe();
        thread::sleep(Duration::from_millis(200));
    }
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Min(10),
            Constraint::Length(2),
        ])
        .split(frame.area());

    let monitor_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Rgb(55, 70, 100)))
        .title(Span::styled(
            format!(" {PRODUCT_SHORT_NAME} Monitor "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let monitor_inner = monitor_block.inner(areas[0]);
    frame.render_widget(monitor_block, areas[0]);
    let monitor_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(monitor_inner);

    let stage_style = Style::default()
        .fg(stage_color(app.stage))
        .add_modifier(Modifier::BOLD);
    let monitor_line = Line::from(vec![
        Span::styled(
            PRODUCT_SHORT_NAME,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(spinner_glyph(app.spinner), stage_style),
        Span::raw(" "),
        Span::styled(app.stage.label(), stage_style),
        Span::raw("  "),
        Span::styled(progress_label(app), Style::default().fg(Color::White)),
        Span::raw("  "),
        Span::styled(
            format!(
                "{} nums · {} chars",
                app.progress_numbers, app.progress_output_chars
            ),
            Style::default().fg(Color::LightBlue),
        ),
        Span::raw("  "),
        Span::styled(
            format!(
                "monitoring {} sessions",
                app.config.monitored_thread_ids.len()
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ]);
    frame.render_widget(Paragraph::new(monitor_line), monitor_rows[0]);

    let gauge = Gauge::default()
        .gauge_style(
            Style::default()
                .fg(stage_color(app.stage))
                .bg(Color::Rgb(25, 31, 48)),
        )
        .ratio(progress_ratio(app))
        .label(format!("{}%", (progress_ratio(app) * 100.0).round() as u16));
    frame.render_widget(gauge, monitor_rows[1]);

    let stream = if app.progress_stream.is_empty() {
        format!("{}  ·  {}", app.progress_message, app.status)
    } else {
        format!("{}  ·  {}", app.progress_stream, app.progress_message)
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("stream ", Style::default().fg(Color::DarkGray)),
            Span::styled(stream, Style::default().fg(Color::Gray)),
        ]))
        .wrap(Wrap { trim: true }),
        monitor_rows[2],
    );

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(44), Constraint::Percentage(56)])
        .split(areas[1]);

    let left = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(34), Constraint::Percentage(66)])
        .split(body[0]);

    let monitoring_threads = app.monitoring_threads();
    let monitoring_items = monitoring_threads
        .iter()
        .map(|thread| {
            let title = thread
                .name
                .as_deref()
                .or_else(|| (!thread.preview.is_empty()).then_some(thread.preview.as_str()))
                .unwrap_or("untitled");
            let parent_marker = if app
                .parent
                .as_ref()
                .is_some_and(|parent| parent.id == thread.id)
            {
                "▸"
            } else {
                " "
            };
            let (lamp, lamp_style, result_text) = thread_status(app, thread);
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(parent_marker, Style::default().fg(Color::White)),
                    Span::raw(" "),
                    Span::styled(lamp, lamp_style),
                    Span::raw(" "),
                    Span::styled(
                        truncate(title, 20),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::styled(short_id(&thread.id), Style::default().fg(Color::DarkGray)),
                    Span::raw(" "),
                    Span::styled(
                        thread.model.as_deref().unwrap_or("unknown"),
                        Style::default().fg(Color::Gray),
                    ),
                ]),
                Line::from(Span::styled(result_text, lamp_style)),
            ])
        })
        .collect::<Vec<_>>();
    let monitoring = List::new(monitoring_items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(
                    Style::default().fg(if app.focus_pane == FocusPane::Monitoring {
                        Color::Green
                    } else {
                        Color::Rgb(55, 70, 100)
                    }),
                )
                .title(format!(
                    " Monitoring · {} ",
                    app.config.monitored_thread_ids.len()
                )),
        )
        .highlight_style(Style::default().bg(Color::Rgb(25, 75, 55)).fg(Color::White));
    let mut monitoring_state = ListState::default();
    if app.focus_pane == FocusPane::Monitoring && !monitoring_threads.is_empty() {
        monitoring_state.select(Some(app.monitoring_selected));
    }
    frame.render_stateful_widget(monitoring, left[0], &mut monitoring_state);

    let rows = app.session_rows();
    let items = rows
        .iter()
        .map(|row| {
            let thread = &app.threads[row.thread_index];
            let title = thread
                .name
                .as_deref()
                .or_else(|| (!thread.preview.is_empty()).then_some(thread.preview.as_str()))
                .unwrap_or("untitled");
            let tree_prefix = if row.depth == 0 {
                "".to_string()
            } else {
                format!(
                    "{}{} ",
                    "  ".repeat(row.depth.saturating_sub(1)),
                    if row.is_child { "└─" } else { "├─" }
                )
            };
            let branch = if thread.ephemeral {
                "ephemeral"
            } else if row.is_child {
                "side"
            } else {
                "root"
            };
            let parent_marker = if app
                .parent
                .as_ref()
                .is_some_and(|parent| parent.id == thread.id)
            {
                "▸"
            } else {
                " "
            };
            let (lamp, lamp_style, _) = thread_status(app, thread);
            let probe = app.probe_history.get(&thread.id);
            let expected_model = thread.model.as_deref().unwrap_or("unknown");
            let detected_model = probe
                .and_then(|record| record.analysis.as_ref())
                .map(|analysis| analysis.prediction_name.as_str())
                .unwrap_or("no probe");
            let match_color = probe
                .and_then(|record| record.analysis.as_ref())
                .map(|analysis| {
                    if analysis
                        .prediction_name
                        .to_ascii_lowercase()
                        .contains(&expected_model.to_ascii_lowercase())
                    {
                        Color::Green
                    } else {
                        Color::Red
                    }
                })
                .unwrap_or(Color::DarkGray);
            let probe_time = probe
                .map(|record| relative_time(record.timestamp_ms))
                .unwrap_or_else(|| "never".into());
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(parent_marker, Style::default().fg(Color::White)),
                    Span::raw(" "),
                    Span::styled(lamp, lamp_style),
                    Span::raw(" "),
                    Span::styled(tree_prefix, Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        title,
                        Style::default()
                            .fg(model_color(thread.model.as_deref().unwrap_or("")))
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(short_id(&thread.id), Style::default().fg(Color::DarkGray)),
                    Span::raw("  "),
                    Span::styled(branch, Style::default().fg(Color::Rgb(130, 145, 175))),
                    Span::raw("  "),
                    Span::styled(expected_model, Style::default().fg(Color::Gray)),
                ]),
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("{} | {}", expected_model, detected_model),
                        Style::default().fg(match_color),
                    ),
                    Span::styled(
                        format!(" [{}]", probe_time),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]),
            ])
        })
        .collect::<Vec<_>>();

    let mut state = ListState::default();
    if app.focus_pane == FocusPane::Sessions && !rows.is_empty() {
        state.select(Some(app.selected_row));
    }
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(
                    Style::default().fg(if app.focus_pane == FocusPane::Sessions {
                        Color::Cyan
                    } else {
                        Color::Rgb(55, 70, 100)
                    }),
                )
                .title(format!(" Sessions · {} ", rows.len())),
        )
        .highlight_style(Style::default().bg(Color::Rgb(25, 55, 95)).fg(Color::White));
    frame.render_stateful_widget(list, left[1], &mut state);

    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(52), Constraint::Min(8)])
        .split(body[1]);

    let preview_title = app
        .selected_thread()
        .map(|thread| {
            let title = thread
                .name
                .as_deref()
                .or_else(|| (!thread.preview.is_empty()).then_some(thread.preview.as_str()))
                .unwrap_or("untitled");
            format!(" Session preview · {} ", truncate(title, 34))
        })
        .unwrap_or_else(|| " Session preview ".into());
    let mut preview_lines = Vec::new();
    if app.preview_loading {
        preview_lines.push(Line::from(vec![
            Span::styled(
                spinner_glyph(app.spinner),
                Style::default().fg(Color::Yellow),
            ),
            Span::raw(" loading recent messages..."),
        ]));
    } else if app.preview_messages.is_empty() {
        preview_lines.push(Line::from(Span::styled(
            "No recent messages available",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for message in &app.preview_messages {
            let role_color = if message.role == "assistant" {
                Color::Cyan
            } else {
                Color::Green
            };
            preview_lines.push(Line::from(vec![
                Span::styled(
                    format!(
                        "{} ",
                        if message.role == "assistant" {
                            "AI"
                        } else {
                            "YOU"
                        }
                    ),
                    Style::default().fg(role_color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(&message.text, Style::default().fg(Color::Gray)),
            ]));
        }
    }
    let preview = Paragraph::new(preview_lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Rgb(55, 70, 100)))
                .title(preview_title),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(preview, right[0]);

    let result = app.recent_probe.as_ref().or(app.last_probe.as_ref());
    let result_lines = render_result_lines(result, app.spinner);
    let result_block = Paragraph::new(result_lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Rgb(55, 70, 100)))
                .title(" Latest probe · confidence rank "),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(result_block, right[1]);

    let keys = if frame.area().width < 110 {
        "← monitor · → sessions · ↑↓ move · Enter manage · m toggle · p/P probe · c config · q quit"
    } else {
        "← monitor · → sessions · ↑↓ move · Enter manage · m toggle · p partial · P full · c config · q quit"
    };
    let footer_lines = vec![
        Line::from(vec![
            Span::styled("status ", Style::default().fg(Color::DarkGray)),
            Span::styled(&app.status, Style::default().fg(Color::Gray)),
        ]),
        Line::from(Span::styled(keys, Style::default().fg(Color::DarkGray))),
    ];
    frame.render_widget(
        Paragraph::new(footer_lines).wrap(Wrap { trim: true }),
        areas[2],
    );

    if app.config_open {
        draw_config_overlay(frame, app);
    }
    if app.quit_prompt {
        draw_quit_overlay(frame, app);
    }
}

fn handle_config_key(app: &mut App, key: KeyCode) -> bool {
    match key {
        KeyCode::Esc | KeyCode::Char('c') => app.config_open = false,
        KeyCode::Char('q') => {
            app.config_open = false;
            app.quit_prompt = true;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            app.config_cursor = app.config_cursor.saturating_sub(1);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            app.config_cursor = (app.config_cursor + 1).min(4);
        }
        KeyCode::Left => adjust_config_value(app, -1),
        KeyCode::Right | KeyCode::Enter => adjust_config_value(app, 1),
        KeyCode::Char('s') => app.save_config_status(),
        _ => {}
    }
    true
}

fn adjust_config_value(app: &mut App, direction: i64) {
    if app.config_cursor == 4 {
        app.status = "Test notification scheduled in 5 seconds".into();
        schedule_notify_test();
        return;
    }
    match app.config_cursor {
        0 => {
            app.config.partial_samples = if direction < 0 {
                app.config.partial_samples.saturating_sub(1).max(1)
            } else {
                (app.config.partial_samples + 1).min(3)
            };
            app.probe_plan = ProbePlan::partial(app.config.partial_samples);
        }
        1 => {
            app.config.auto_samples = if direction < 0 {
                app.config.auto_samples.saturating_sub(1).max(1)
            } else {
                (app.config.auto_samples + 1).min(3)
            };
        }
        2 => {
            let interval = app.config.auto_interval_secs as i64 + direction * 60;
            app.config.auto_interval_secs = interval.clamp(60, 86_400) as u64;
        }
        3 => app.config.mismatch_action = app.config.mismatch_action.next(),
        _ => {}
    }
    app.save_config_status();
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn draw_config_overlay(frame: &mut ratatui::Frame<'_>, app: &App) {
    let area = centered_rect(72, 64, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta))
        .title(" Config · ↑↓ select · ←→ change ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(9), Constraint::Length(6)])
        .split(inner);
    let items = vec![
        ListItem::new(vec![
            Line::from(Span::styled(
                "Partial samples",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(format!(
                "{} samples · p uses this value",
                app.config.partial_samples
            )),
        ]),
        ListItem::new(vec![
            Line::from(Span::styled(
                "Monitoring samples",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(format!(
                "{} samples per monitored session",
                app.config.auto_samples
            )),
        ]),
        ListItem::new(vec![
            Line::from(Span::styled(
                "Monitoring interval",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(format!(
                "{} seconds between monitored sessions",
                app.config.auto_interval_secs
            )),
        ]),
        ListItem::new(vec![
            Line::from(Span::styled(
                "Mismatch action",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(app.config.mismatch_action.label()),
        ]),
        ListItem::new(vec![
            Line::from(Span::styled(
                "Test notify",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from("Press Enter to notify after 5 seconds"),
        ]),
    ];
    let mut state = ListState::default();
    state.select(Some(app.config_cursor));
    let list = List::new(items)
        .highlight_style(Style::default().bg(Color::Rgb(55, 35, 75)).fg(Color::White))
        .highlight_symbol("▸ ");
    frame.render_stateful_widget(list, sections[0], &mut state);
    let explanation = Paragraph::new(vec![
        Line::from(Span::styled(
            "Monitoring is the target set",
            Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("Every session in Monitoring is probed automatically on the interval."),
        Line::from(format!(
            "{} sessions currently selected",
            app.config.monitored_thread_ids.len()
        )),
        Line::from(Span::styled(
            "fork + continue + abort original remains TODO",
            Style::default().fg(Color::Yellow),
        )),
        Line::from("s save · c/Esc close · q exit prompt"),
    ])
    .wrap(Wrap { trim: true });
    frame.render_widget(explanation, sections[1]);
}

fn draw_quit_overlay(frame: &mut ratatui::Frame<'_>, app: &App) {
    let area = centered_rect(60, 32, frame.area());
    frame.render_widget(Clear, area);
    let lines = vec![
        Line::from(Span::styled(
            "Keep monitor resident?",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from("b  keep running in background and restore state next time"),
        Line::from("x  close monitor and disable resident mode"),
        Line::from("Esc  cancel"),
        Line::from(format!(
            "{} monitored sessions",
            app.config.monitored_thread_ids.len()
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" Exit "),
            )
            .style(Style::default().bg(Color::Rgb(17, 22, 35)))
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn progress_ratio(app: &App) -> f64 {
    match app.stage {
        ProbeStage::Idle | ProbeStage::Loading => 0.0,
        ProbeStage::Preparing => 0.16,
        ProbeStage::Compacting => 0.28,
        ProbeStage::Forking => {
            if app.progress_total == 0 {
                0.25
            } else {
                0.20 + 0.40 * (app.progress_current as f64 / app.progress_total as f64)
            }
        }
        ProbeStage::Requesting => 0.60,
        ProbeStage::Sampling => {
            if app.progress_total == 0 {
                0.65
            } else {
                0.60 + 0.27 * (app.progress_current as f64 / app.progress_total as f64)
            }
        }
        ProbeStage::Verifying => 0.93,
        ProbeStage::Completed => 1.0,
        ProbeStage::Failed => 1.0,
    }
}

fn progress_label(app: &App) -> String {
    match app.stage {
        ProbeStage::Compacting
        | ProbeStage::Forking
        | ProbeStage::Requesting
        | ProbeStage::Sampling
        | ProbeStage::Verifying => {
            format!(
                "{} {}/{}",
                app.stage.label(),
                if app.stage == ProbeStage::Compacting {
                    0
                } else {
                    app.progress_current
                },
                app.progress_total
            )
        }
        _ => app.stage.label().into(),
    }
}

fn spinner_glyph(index: usize) -> &'static str {
    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][index % 10]
}

fn stage_color(stage: ProbeStage) -> Color {
    match stage {
        ProbeStage::Failed => Color::Red,
        ProbeStage::Completed => Color::Green,
        ProbeStage::Verifying => Color::Magenta,
        ProbeStage::Compacting => Color::Blue,
        ProbeStage::Forking => Color::Yellow,
        ProbeStage::Requesting => Color::LightYellow,
        ProbeStage::Sampling => Color::Cyan,
        _ => Color::LightBlue,
    }
}

fn model_color(model: &str) -> Color {
    let value = model.to_ascii_lowercase();
    if value.contains("gpt") {
        Color::Cyan
    } else if value.contains("claude") {
        Color::Magenta
    } else if value.contains("gemini") {
        Color::Yellow
    } else if value.contains("deepseek") {
        Color::Green
    } else {
        Color::LightBlue
    }
}

fn model_logo(model: &str, frame: usize) -> &'static str {
    let value = model.to_ascii_lowercase();
    if value.contains("gpt") {
        ["◉", "◎", "◉", "●"][frame % 4]
    } else if value.contains("claude") {
        ["✦", "✧", "✦", "✧"][frame % 4]
    } else if value.contains("gemini") {
        ["◇", "◆", "◇", "◆"][frame % 4]
    } else if value.contains("deepseek") {
        ["◈", "◇", "◈", "◇"][frame % 4]
    } else {
        ["●", "○", "●", "○"][frame % 4]
    }
}

fn thread_status(app: &App, thread: &ThreadInfo) -> (&'static str, Style, String) {
    if app.busy
        && app
            .parent
            .as_ref()
            .is_some_and(|parent| parent.id == thread.id)
    {
        return (
            "●",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            app.stage.label().into(),
        );
    }
    let Some(record) = app.probe_history.get(&thread.id) else {
        return (
            "○",
            Style::default().fg(Color::DarkGray),
            "no probe [never]".into(),
        );
    };
    let expected = thread
        .model
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some(analysis) = &record.analysis else {
        return (
            "●",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            format!("failed [{}]", relative_time(record.timestamp_ms)),
        );
    };
    let detected = analysis.prediction_name.clone();
    let matches = detected.to_ascii_lowercase().contains(&expected);
    if matches {
        (
            "●",
            Style::default().fg(Color::Green),
            format!("{} [{}]", detected, relative_time(record.timestamp_ms)),
        )
    } else {
        (
            "●",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            format!("{} [{}]", detected, relative_time(record.timestamp_ms)),
        )
    }
}

fn render_result_lines(record: Option<&ProbeRecord>, spinner: usize) -> Vec<Line<'static>> {
    let Some(record) = record else {
        return vec![
            Line::from(Span::styled(
                "No probe yet",
                Style::default().fg(Color::DarkGray),
            )),
            Line::from("Press p for partial or P for full fingerprinting"),
        ];
    };
    let analysis = record.analysis.as_ref();
    let prediction = analysis
        .map(|item| item.prediction_name.clone())
        .unwrap_or_else(|| "unscored".into());
    let confidence = analysis
        .and_then(|item| item.probability)
        .map(|value| format!("{value:.1}%", value = value * 100.0))
        .unwrap_or_else(|| "partial / n/a".into());
    let used = analysis.map(|item| item.used_outputs).unwrap_or(0);
    let total = record.sample_count.max(record.outputs.len()).max(1);
    let mode = if record.probe_mode.is_empty() {
        "partial"
    } else {
        record.probe_mode.as_str()
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(
            model_logo(&prediction, spinner),
            Style::default().fg(model_color(&prediction)),
        ),
        Span::raw(" "),
        Span::styled(
            prediction,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(confidence, Style::default().fg(Color::Green)),
        Span::raw("  "),
        Span::styled(
            format!("{}/{} samples · {}", used, total, mode),
            Style::default().fg(Color::Gray),
        ),
    ])];
    lines.push(Line::from(Span::styled(
        format!(
            "latest · {} · {}",
            if record.timestamp_text.is_empty() {
                "unknown time"
            } else {
                record.timestamp_text.as_str()
            },
            relative_time(record.timestamp_ms)
        ),
        Style::default().fg(Color::DarkGray),
    )));
    if let Some(analysis) = analysis {
        let max_score = analysis
            .results
            .first()
            .map(|item| item.score)
            .unwrap_or(1.0)
            .max(0.001);
        for (rank, item) in analysis.results.iter().take(5).enumerate() {
            let width = ((item.score.max(0.0) / max_score) * 14.0).round() as usize;
            lines.push(Line::from(vec![
                Span::styled(
                    format!("#{:<2} ", rank + 1),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(
                    format!("{:<22}", truncate(&item.display_name, 22)),
                    Style::default().fg(model_color(&item.model)),
                ),
                Span::styled(
                    "█".repeat(width),
                    Style::default().fg(model_color(&item.model)),
                ),
                Span::styled(
                    format!(" {:.2}", item.score),
                    Style::default().fg(Color::Gray),
                ),
            ]));
        }
        lines.push(Line::from(Span::styled(
            format!("evidence · {}", analysis.evidence.reason),
            Style::default().fg(Color::DarkGray),
        )));
    }
    lines.push(Line::from(Span::styled(
        format!(
            "{} ms · {}",
            record.duration_ms,
            truncate(record.output.lines().next().unwrap_or(""), 90)
        ),
        Style::default().fg(Color::DarkGray),
    )));
    lines
}

fn expand_home(value: String) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(value)
}

fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

fn truncate(value: &str, max_chars: usize) -> String {
    let compact = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut output = compact.chars().take(max_chars).collect::<String>();
    if compact.chars().count() > max_chars {
        output.push('…');
    }
    output
}

fn current_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn timestamp_text(timestamp_ms: u64) -> String {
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

fn relative_time(timestamp_ms: u64) -> String {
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

fn notify_mismatch(message: &str) {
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

fn escape_applescript_string(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

fn failed_probe_record(parent_thread_id: &str, probe_mode: &str) -> ProbeRecord {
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
    }
}

fn schedule_notify_test() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(5));
        notify_mismatch(&format!("Test notification from {PRODUCT_NAME}"));
    });
}

fn thread_parent_id(thread: &ThreadInfo) -> Option<&str> {
    thread
        .parent_thread_id
        .as_deref()
        .or(thread.forked_from_id.as_deref())
        .or(thread.attached_to_thread_id.as_deref())
}

fn build_session_rows(threads: &[ThreadInfo], hidden_ids: &[String]) -> Vec<SessionRow> {
    let hidden = hidden_ids.iter().collect::<HashSet<_>>();
    let ids = threads
        .iter()
        .enumerate()
        .filter(|(_, thread)| !hidden.contains(&thread.id))
        .map(|(index, thread)| (thread.id.as_str(), index))
        .collect::<HashMap<_, _>>();
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, thread) in threads.iter().enumerate() {
        if hidden.contains(&thread.id) {
            continue;
        }
        if let Some(parent) = thread_parent_id(thread)
            && ids.contains_key(parent)
        {
            children.entry(parent.to_owned()).or_default().push(index);
        }
    }
    let mut rows = Vec::with_capacity(threads.len());
    let mut visited = HashSet::new();
    for (index, thread) in threads.iter().enumerate() {
        if hidden.contains(&thread.id) {
            continue;
        }
        let parent_is_visible =
            thread_parent_id(thread).is_some_and(|parent| ids.contains_key(parent));
        if !parent_is_visible {
            append_session_rows_recursive(
                index,
                0,
                false,
                threads,
                &children,
                &mut visited,
                &mut rows,
            );
        }
    }
    for index in 0..threads.len() {
        if hidden.contains(&threads[index].id) {
            continue;
        }
        if !visited.contains(&index) {
            append_session_rows_recursive(
                index,
                0,
                false,
                threads,
                &children,
                &mut visited,
                &mut rows,
            );
        }
    }
    rows
}

fn append_session_rows_recursive(
    index: usize,
    depth: usize,
    is_child: bool,
    threads: &[ThreadInfo],
    children: &HashMap<String, Vec<usize>>,
    visited: &mut HashSet<usize>,
    rows: &mut Vec<SessionRow>,
) {
    if !visited.insert(index) {
        return;
    }
    rows.push(SessionRow {
        thread_index: index,
        depth,
        is_child,
    });
    if let Some(child_indexes) = children.get(&threads[index].id) {
        for &child in child_indexes {
            append_session_rows_recursive(child, depth + 1, true, threads, children, visited, rows);
        }
    }
}

fn message_from_rollout_record(value: &Value) -> Option<PreviewMessage> {
    let payload = value.get("payload")?;
    let message = if payload.get("type").and_then(Value::as_str) == Some("message") {
        payload
    } else if payload.get("type").and_then(Value::as_str) == Some("item_completed") {
        payload.get("item")?
    } else {
        return None;
    };
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| match message.get("type").and_then(Value::as_str) {
            Some("AgentMessage") | Some("agentMessage") => Some("assistant".into()),
            Some("UserMessage") | Some("userMessage") => Some("user".into()),
            _ => None,
        })?;
    if role != "user" && role != "assistant" {
        return None;
    }
    let text = message
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| message.get("content").map(value_text))?;
    let text = truncate(&text, 240);
    if text.is_empty() {
        return None;
    }
    Some(PreviewMessage { role, text })
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(value_text).collect::<Vec<_>>().join(" "),
        Value::Object(object) => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                text.into()
            } else if let Some(content) = object.get("content") {
                value_text(content)
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

fn load_preview(thread: &ThreadInfo, history_path: &PathBuf) -> Result<PreviewData> {
    let mut messages = Vec::new();
    let rollout_path = thread.path.clone().or_else(|| {
        let codex_home = expand_home("~/.codex".into());
        find_latest_rollout_path(&codex_home, &thread.id).ok()
    });
    if let Some(path) = rollout_path
        && path.is_file()
    {
        let file = fs::File::open(path)?;
        for line in BufReader::new(file).lines() {
            let line = line?;
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && let Some(message) = message_from_rollout_record(&value)
            {
                if messages.last().is_some_and(|previous: &PreviewMessage| {
                    previous.role == message.role && previous.text == message.text
                }) {
                    continue;
                }
                messages.push(message);
                if messages.len() > 8 {
                    messages.remove(0);
                }
            }
        }
    }
    let recent_probe = latest_probe_for(history_path, &thread.id)?;
    Ok(PreviewData {
        messages,
        recent_probe,
    })
}

fn latest_probe_for(path: &PathBuf, thread_id: &str) -> Result<Option<ProbeRecord>> {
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

fn load_probe_history(path: &PathBuf) -> HashMap<String, ProbeRecord> {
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

fn persist_probe(path: &PathBuf, record: &ProbeRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, record)?;
    file.write_all(b"\n")?;
    Ok(())
}

fn ws_connect(socket: &PathBuf) -> Result<WebSocket<UnixStream>> {
    let stream =
        UnixStream::connect(socket).with_context(|| format!("connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(180)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let request = concat!(
        "GET / HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "Upgrade: websocket\r\n",
        "Connection: Upgrade\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        "Sec-WebSocket-Version: 13\r\n\r\n"
    );
    (&stream).write_all(request.as_bytes())?;
    let mut response = Vec::new();
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        (&stream).read_exact(&mut byte)?;
        response.push(byte[0]);
        if response.len() > 16 * 1024 {
            return Err(anyhow!("Codex WebSocket handshake response is too large"));
        }
    }
    let response_text = String::from_utf8_lossy(&response);
    if !response_text.starts_with("HTTP/1.1 101") {
        return Err(anyhow!("Codex WebSocket handshake failed: {response_text}"));
    }
    Ok(WebSocket::from_raw_socket(stream, Role::Client, None))
}

fn rpc(socket: &mut WebSocket<UnixStream>, id: u64, method: &str, params: Value) -> Result<Value> {
    rpc_observed(socket, id, method, params, |_| {})
}

fn rpc_observed(
    socket: &mut WebSocket<UnixStream>,
    id: u64,
    method: &str,
    params: Value,
    mut observer: impl FnMut(&Value),
) -> Result<Value> {
    socket.send(Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?
        .into(),
    ))?;

    loop {
        let message = socket.read()?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)?;
        observer(&value);
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            if let Some(error) = value.get("error") {
                return Err(anyhow!("RPC {method} failed: {error}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

fn is_compaction_event(value: &Value) -> bool {
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if method.contains("compact") || method.contains("compaction") {
        return true;
    }
    value
        .pointer("/params/item/type")
        .and_then(Value::as_str)
        .map(|item_type| {
            let item_type = item_type.to_ascii_lowercase();
            item_type.contains("compact") || item_type.contains("compaction")
        })
        .unwrap_or(false)
}

fn initialize(socket: &mut WebSocket<UnixStream>) -> Result<()> {
    rpc(
        socket,
        1,
        "initialize",
        json!({
            "clientInfo": {
                "name": PRODUCT_SLUG,
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {
                "experimentalApi": true
            }
        }),
    )?;
    Ok(())
}

fn load_threads(socket_path: &PathBuf, limit: usize) -> Result<Vec<ThreadInfo>> {
    let mut socket = ws_connect(socket_path)?;
    initialize(&mut socket)?;
    let result = rpc(
        &mut socket,
        2,
        "thread/list",
        json!({
            "limit": limit,
            "sortKey": "recency_at",
            "sortDirection": "desc",
            "archived": false,
            "useStateDbOnly": true
        }),
    )?;
    let response: ThreadListResponse = serde_json::from_value(result)?;
    Ok(response.data)
}

fn run_probe(
    _socket_path: &PathBuf,
    parent: &ThreadInfo,
    plan: ProbePlan,
    tx: &Sender<UiEvent>,
) -> Result<ProbeRecord> {
    let started = Instant::now();
    let parent_thread_id = parent.id.as_str();
    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Preparing,
        0,
        plan.samples,
        0,
        0,
        "",
        "copying session context and tools",
    );
    let snapshot = SnapshotServer::start(parent)?;
    let mut socket = ws_connect(&snapshot.socket_path)?;
    initialize(&mut socket)?;

    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Preparing,
        0,
        plan.samples,
        0,
        0,
        "",
        "restoring paginated context",
    );
    rpc_observed(
        &mut socket,
        2,
        "thread/resume",
        json!({
            "threadId": parent.id,
            "path": snapshot.rollout_path,
            "excludeTurns": true
        }),
        |value| {
            if is_compaction_event(value) {
                send_progress(
                    tx,
                    parent_thread_id,
                    ProbeStage::Compacting,
                    0,
                    plan.samples,
                    0,
                    0,
                    "",
                    "context compacting",
                );
            }
        },
    )?;

    let challenges = generate_challenges(plan.samples)?;
    let mut fork_thread_ids = Vec::with_capacity(challenges.len());
    let mut probe_turn_ids = Vec::with_capacity(challenges.len());
    let mut outputs = Vec::with_capacity(challenges.len());
    let mut canaries = Vec::with_capacity(challenges.len());
    for (index, challenge) in challenges.iter().enumerate() {
        let current = index + 1;
        send_progress(
            tx,
            parent_thread_id,
            ProbeStage::Forking,
            current,
            challenges.len(),
            0,
            0,
            "",
            &format!("creating prediction fork {current}/{}", challenges.len()),
        );
        let fork = rpc(
            &mut socket,
            3 + (index as u64 * 2),
            "thread/fork",
            json!({
                "threadId": parent.id,
                "experimentalPredictionMode": true,
                "ephemeral": true,
                "excludeTurns": true
            }),
        )
        .map_err(|error| {
            anyhow!(
                "strict prediction fork failed for {}: {error:#}",
                short_id(&parent.id)
            )
        })?;
        let fork_thread_id = fork
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("fork response has no thread id"))?
            .to_string();
        fork_thread_ids.push(fork_thread_id.clone());
        canaries.push(challenge.prompt.clone());

        send_progress(
            tx,
            parent_thread_id,
            ProbeStage::Requesting,
            current,
            challenges.len(),
            0,
            0,
            "",
            &format!("requesting canary {current}/{}", challenges.len()),
        );
        let turn = rpc(
            &mut socket,
            4 + (index as u64 * 2),
            "turn/start",
            json!({
                "threadId": fork_thread_id,
                "input": [{"type": "text", "text": challenge.prompt}]
            }),
        )?;
        let turn_id = turn
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("turn response has no turn id"))?
            .to_string();
        probe_turn_ids.push(turn_id);
        let output =
            collect_turn_output(&mut socket, tx, parent_thread_id, current, challenges.len())?;
        if output.is_empty() {
            return Err(anyhow!("probe completed without an agent message"));
        }
        outputs.push(output);
    }

    let detector = Detector::load(&LoadOptions::default()).context("load lmfpd reference bank")?;
    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Verifying,
        challenges.len(),
        challenges.len(),
        outputs.iter().map(|output| count_numbers(output)).sum(),
        outputs.iter().map(String::len).sum(),
        outputs
            .last()
            .and_then(|output| output.lines().last())
            .unwrap_or(""),
        "scoring confidence and ranking",
    );
    let analysis_outputs = outputs
        .iter()
        .zip(&challenges)
        .map(|(text, challenge)| Output {
            text: text.clone(),
            expected_count: challenge.expected_count,
        })
        .collect::<Vec<_>>();
    let analysis = Some(
        detector
            .analyze(&analysis_outputs, plan.strict)
            .map_err(|error| anyhow!("fingerprint scoring failed: {error}"))?,
    );

    let completed_at = current_timestamp_ms();
    Ok(ProbeRecord {
        parent_thread_id: parent.id.clone(),
        fork_thread_id: fork_thread_ids.first().cloned().unwrap_or_default(),
        probe_turn_id: probe_turn_ids.first().cloned().unwrap_or_default(),
        challenge_id: challenges
            .first()
            .map(|challenge| challenge.id.clone())
            .unwrap_or_default(),
        expected_count: challenges
            .first()
            .map(|challenge| challenge.expected_count)
            .unwrap_or_default(),
        fork_mode: "prediction".into(),
        request_equivalence: "verified_by_prediction_mode".into(),
        duration_ms: started.elapsed().as_millis(),
        canary: canaries.first().cloned().unwrap_or_default(),
        output: outputs.join("\n--- sample ---\n"),
        probe_mode: plan.label.into(),
        sample_count: outputs.len(),
        fork_thread_ids,
        probe_turn_ids,
        canaries,
        outputs,
        analysis,
        status: "completed".into(),
        timestamp_ms: completed_at,
        timestamp_text: timestamp_text(completed_at),
    })
}

#[allow(clippy::too_many_arguments)]
fn send_progress(
    tx: &Sender<UiEvent>,
    parent_thread_id: &str,
    stage: ProbeStage,
    current: usize,
    total: usize,
    number_count: usize,
    output_chars: usize,
    stream_line: &str,
    message: &str,
) {
    let _ = tx.send(UiEvent::Progress(ProbeProgress {
        parent_thread_id: parent_thread_id.into(),
        stage,
        current,
        total,
        number_count,
        output_chars,
        stream_line: truncate(stream_line, 120),
        message: message.into(),
    }));
}

fn collect_turn_output(
    socket: &mut WebSocket<UnixStream>,
    tx: &Sender<UiEvent>,
    parent_thread_id: &str,
    current: usize,
    total: usize,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut output = String::new();
    let mut turn_completed = false;
    while Instant::now() < deadline {
        let message = socket.read()?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)?;
        let method = value
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if is_compaction_event(&value) {
            send_progress(
                tx,
                parent_thread_id,
                ProbeStage::Compacting,
                current,
                total,
                count_numbers(&output),
                output.len(),
                output.lines().last().unwrap_or(""),
                "context compacting",
            );
        }
        if method.contains("delta")
            && let Some(delta) = value
                .pointer("/params/delta")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/params/text").and_then(Value::as_str))
        {
            output.push_str(delta);
            send_progress(
                tx,
                parent_thread_id,
                ProbeStage::Sampling,
                current,
                total,
                count_numbers(&output),
                output.len(),
                output.lines().last().unwrap_or(""),
                &format!("streaming sample {current}/{total}"),
            );
        }
        if method == "item/completed" {
            let item = value
                .pointer("/params/item")
                .cloned()
                .unwrap_or(Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("agentMessage")
                && let Some(text) = item.get("text").and_then(Value::as_str)
            {
                output = text.to_owned();
            }
        }
        if method == "turn/completed" {
            send_progress(
                tx,
                parent_thread_id,
                ProbeStage::Sampling,
                current,
                total,
                count_numbers(&output),
                output.len(),
                output.lines().last().unwrap_or(""),
                &format!("sample {current}/{total} completed"),
            );
            turn_completed = true;
            break;
        }
    }
    if !turn_completed {
        return Err(anyhow!("turn timed out before turn/completed"));
    }
    Ok(output)
}

fn count_numbers(text: &str) -> usize {
    let mut count = 0;
    let mut in_number = false;
    for character in text.chars() {
        if character.is_ascii_digit() {
            if !in_number {
                count += 1;
                in_number = true;
            }
        } else {
            in_number = false;
        }
    }
    count
}

struct SnapshotServer {
    root: PathBuf,
    socket_path: PathBuf,
    rollout_path: PathBuf,
    child: Child,
}

impl SnapshotServer {
    fn start(parent: &ThreadInfo) -> Result<Self> {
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
        let root = PathBuf::from(format!("/tmp/sfdc-{stamp}"));
        let relative = source_rollout
            .strip_prefix(&sessions_root)
            .context("rollout is outside Codex sessions")?;
        let rollout_path = root.join("sessions").join(relative);
        let socket_path = root.join("app-server.sock");
        let mut child: Option<Child> = None;
        let result = (|| -> Result<Self> {
            fs::create_dir_all(&root)?;
            copy_rollout_lineage(&codex_home, &root, source_rollout.clone())?;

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
                    let path = PathBuf::from(
                        "/Users/summer/.codex/packages/app-server-daemon/current/bin/codex",
                    );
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

fn find_latest_rollout_path(codex_home: &Path, thread_id: &str) -> Result<PathBuf> {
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

fn copy_rollout_lineage(codex_home: &Path, snapshot_root: &Path, initial: PathBuf) -> Result<()> {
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
        let destination = snapshot_root.join("sessions").join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source, &destination)?;

        if let Some(source_thread_id) = history_base_thread_id(&source)? {
            let source_rollout = find_lineage_rollout_path(codex_home, &source_thread_id)?;
            pending.push(source_rollout);
        }
    }

    Ok(())
}

fn history_base_thread_id(path: &Path) -> Result<Option<String>> {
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

fn find_lineage_rollout_path(codex_home: &Path, thread_id: &str) -> Result<PathBuf> {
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
            if !name.ends_with(&suffix) {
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
