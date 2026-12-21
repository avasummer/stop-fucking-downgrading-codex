use anyhow::Result;
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use crate::{
    model::{
        AppConfig, Args, FocusPane, MismatchAction, PreviewMessage, ProbePlan, ProbeRecord,
        ProbeStage, SessionRow, ThreadInfo, UiEvent,
    },
    probe::run_probe,
    rpc::{load_threads, resume_in_new_session},
    sessions::{build_session_rows, load_preview},
    storage::{
        current_timestamp_ms, expand_home, failed_probe_record, history_path, load_config,
        load_probe_history, notify_mismatch, persist_probe, save_config, short_id,
    },
    ui::{draw, handle_config_key},
};

pub(crate) struct App {
    pub(crate) socket: PathBuf,
    pub(crate) session_limit: usize,
    pub(crate) explicit_thread: Option<String>,
    pub(crate) config: AppConfig,
    pub(crate) interval: Duration,
    pub(crate) history_path: PathBuf,
    pub(crate) threads: Vec<ThreadInfo>,
    pub(crate) selected_row: usize,
    pub(crate) monitoring_selected: usize,
    pub(crate) focus_pane: FocusPane,
    pub(crate) parent: Option<ThreadInfo>,
    pub(crate) last_probe: Option<ProbeRecord>,
    pub(crate) recent_probe: Option<ProbeRecord>,
    pub(crate) probe_history: HashMap<String, ProbeRecord>,
    pub(crate) preview_thread_id: Option<String>,
    pub(crate) preview_messages: Vec<PreviewMessage>,
    pub(crate) preview_loading: bool,
    pub(crate) status: String,
    pub(crate) busy: bool,
    pub(crate) stage: ProbeStage,
    pub(crate) progress_current: usize,
    pub(crate) progress_total: usize,
    pub(crate) progress_numbers: usize,
    pub(crate) progress_output_chars: usize,
    pub(crate) progress_stream: String,
    pub(crate) progress_message: String,
    pub(crate) progress_started: Option<Instant>,
    pub(crate) spinner: usize,
    pub(crate) probe_plan: ProbePlan,
    pub(crate) auto_probe: bool,
    pub(crate) monitor_next_probes: HashMap<String, Instant>,
    pub(crate) auto_cursor: usize,
    pub(crate) active_probe_ids: HashSet<String>,
    pub(crate) monitor_retries: HashMap<String, (usize, Instant)>,
    pub(crate) config_open: bool,
    pub(crate) config_cursor: usize,
    pub(crate) quit_prompt: bool,
    pub(crate) tx: Sender<UiEvent>,
    pub(crate) rx: Receiver<UiEvent>,
}

impl App {
    pub(crate) fn new(args: Args) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut config = load_config();
        config.partial_samples = config.partial_samples.clamp(1, 3);
        config.auto_samples = config.auto_samples.clamp(1, 3);
        if let Some(interval_secs) = args.interval_secs {
            config.auto_interval_secs = interval_secs.max(1);
        }
        let interval = Duration::from_secs(config.auto_interval_secs.max(1));
        let history_path = history_path();
        let probe_history = load_probe_history(&history_path);
        let has_monitoring = !config.monitored_thread_ids.is_empty();
        let mut app = Self {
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
            probe_history,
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
            monitor_next_probes: HashMap::new(),
            auto_cursor: 0,
            active_probe_ids: HashSet::new(),
            monitor_retries: HashMap::new(),
            config_open: false,
            config_cursor: 0,
            quit_prompt: false,
            tx,
            rx,
        };
        let monitored_ids = app.config.monitored_thread_ids.clone();
        for thread_id in monitored_ids {
            app.schedule_monitor_from_last_success(&thread_id);
        }
        app
    }

    fn schedule_monitor_from_last_success(&mut self, thread_id: &str) {
        let now = Instant::now();
        let last_success_ms = self
            .probe_history
            .get(thread_id)
            .filter(|record| record.status == "completed" && record.timestamp_ms > 0)
            .map(|record| record.timestamp_ms);
        let due = monitor_deadline(last_success_ms, self.interval, current_timestamp_ms(), now);
        self.monitor_next_probes.insert(thread_id.to_owned(), due);
    }

    pub(crate) fn start_reload(&mut self) {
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

    pub(crate) fn start_probe(&mut self, plan: ProbePlan) {
        let Some(parent) = self.parent.clone() else {
            self.status = "Select a parent session first".into();
            return;
        };
        if self.active_probe_ids.contains(&parent.id) {
            self.status = format!("Probe already running for {}", short_id(&parent.id));
            return;
        }
        let plan = plan.with_astra_audio(self.config.astra_audio_probe);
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

    pub(crate) fn maybe_start_auto_probe(&mut self) {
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
        let now = Instant::now();
        let ids = self.config.monitored_thread_ids.clone();
        let due_index = (0..ids.len())
            .map(|offset| (self.auto_cursor.wrapping_add(offset)) % ids.len())
            .find(|index| {
                let thread_id = &ids[*index];
                !self.active_probe_ids.contains(thread_id)
                    && self
                        .monitor_next_probes
                        .get(thread_id)
                        .is_none_or(|deadline| now >= *deadline)
            });
        let Some(index) = due_index else {
            return;
        };
        let thread_id = ids[index].clone();
        self.auto_cursor = (index + 1) % ids.len();
        if let Some(thread) = self
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .cloned()
        {
            self.parent = Some(thread);
            self.monitor_retries.remove(&thread_id);
            self.start_probe(ProbePlan::auto(self.config.auto_samples));
        } else {
            self.monitor_next_probes
                .insert(thread_id.clone(), now + Duration::from_secs(1));
            self.status = format!(
                "Monitoring session {} is not in the current session list",
                short_id(&thread_id)
            );
        }
    }

    pub(crate) fn spinner_tick(&mut self) {
        self.spinner = self.spinner.wrapping_add(1);
    }

    pub(crate) fn session_rows(&self) -> Vec<SessionRow> {
        build_session_rows(&self.threads, &self.config.monitored_thread_ids)
    }

    pub(crate) fn monitoring_threads(&self) -> Vec<ThreadInfo> {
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

    pub(crate) fn toggle_monitoring(&mut self) {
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
            self.monitor_next_probes.remove(&selected_id);
            self.status = format!("Removed {} from Monitoring", short_id(&selected_id));
        } else {
            self.config.monitored_thread_ids.push(selected_id.clone());
            self.monitor_next_probes
                .insert(selected_id.clone(), Instant::now());
            self.status = format!("Added {} to Monitoring", short_id(&selected_id));
        }
        self.auto_probe = !self.config.monitored_thread_ids.is_empty();
        let _ = save_config(&self.config);
        self.selected_row = self
            .selected_row
            .min(self.session_rows().len().saturating_sub(1));
        self.monitoring_selected = self
            .monitoring_selected
            .min(self.monitoring_threads().len().saturating_sub(1));
    }

    pub(crate) fn save_config_status(&mut self) {
        self.interval = Duration::from_secs(self.config.auto_interval_secs.max(1));
        let monitored_ids = self.config.monitored_thread_ids.clone();
        for thread_id in monitored_ids {
            self.schedule_monitor_from_last_success(&thread_id);
        }
        match save_config(&self.config) {
            Ok(()) => self.status = "Configuration saved".into(),
            Err(error) => self.status = format!("Configuration save failed: {error:#}"),
        }
    }

    pub(crate) fn selected_thread(&self) -> Option<&ThreadInfo> {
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

    pub(crate) fn move_selection(&mut self, delta: isize) {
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

    pub(crate) fn ensure_preview(&mut self) {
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

    pub(crate) fn poll_events(&mut self) {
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
                                self.schedule_monitor_from_last_success(&record.parent_thread_id);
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
                                    self.monitor_next_probes.insert(
                                        parent_thread_id.clone(),
                                        Instant::now() + self.interval,
                                    );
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
                UiEvent::Resume {
                    parent_thread_id,
                    result,
                } => match result {
                    Ok(resumed) => {
                        self.status = format!(
                            "MISMATCH RESUMED · new session {} · turn {}",
                            short_id(&resumed.new_thread_id),
                            short_id(&resumed.turn_id)
                        );
                        notify_mismatch(&format!(
                            "Mismatch resumed in new session {} from {}",
                            short_id(&resumed.new_thread_id),
                            short_id(&parent_thread_id)
                        ));
                        self.start_reload();
                    }
                    Err(error) => {
                        self.status = format!(
                            "MISMATCH RESUME FAILED · {} · {}",
                            short_id(&parent_thread_id),
                            error
                        );
                        notify_mismatch(&format!(
                            "Mismatch resume failed for {}: {}",
                            short_id(&parent_thread_id),
                            error
                        ));
                    }
                },
            }
        }
    }

    pub(crate) fn select_parent(&mut self) {
        if let Some(thread) = self.selected_thread().cloned() {
            self.parent = Some(thread.clone());
            self.status = format!("Parent selected: {}", short_id(&thread.id));
        }
    }

    pub(crate) fn probe_matches_expected(&self, record: &ProbeRecord) -> bool {
        if record.fingerprint_kind == "astra63_audio" {
            return record.audio_verdict == "heard";
        }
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

    pub(crate) fn handle_auto_mismatch(&mut self, record: &ProbeRecord) {
        let audio_detail;
        let detail = if record.fingerprint_kind == "astra63_audio" {
            audio_detail = format!("native audio {}", record.audio_verdict);
            audio_detail.as_str()
        } else {
            record
                .analysis
                .as_ref()
                .map(|analysis| analysis.prediction_name.as_str())
                .unwrap_or("unscored")
        };
        match self.config.mismatch_action {
            MismatchAction::Notify => {
                notify_mismatch(&format!("Fingerprint mismatch detected: {detail}"));
                self.status = format!("MONITORING MISMATCH · notified · {detail}");
            }
            MismatchAction::ResumeSession => {
                notify_mismatch(&format!(
                    "MONITORING MISMATCH · opening new session resume · {detail}"
                ));
                self.status = format!("MONITORING MISMATCH · opening new session · {detail}");
                let parent_model = self
                    .threads
                    .iter()
                    .find(|thread| thread.id == record.parent_thread_id)
                    .and_then(|thread| thread.model.clone());
                let socket = self.socket.clone();
                let parent_thread_id = record.parent_thread_id.clone();
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let result =
                        resume_in_new_session(&socket, &parent_thread_id, parent_model.as_deref())
                            .map_err(|error| format!("{error:#}"));
                    let _ = tx.send(UiEvent::Resume {
                        parent_thread_id,
                        result,
                    });
                });
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitMode {
    Close,
    Background,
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
    loop {
        app.poll_events();
        app.maybe_start_auto_probe();
        thread::sleep(Duration::from_millis(200));
    }
}

fn monitor_deadline(
    last_success_ms: Option<u64>,
    interval: Duration,
    now_ms: u64,
    now: Instant,
) -> Instant {
    last_success_ms
        .filter(|timestamp_ms| *timestamp_ms > 0)
        .map(|timestamp_ms| {
            let elapsed = Duration::from_millis(now_ms.saturating_sub(timestamp_ms));
            now + interval.saturating_sub(elapsed)
        })
        .unwrap_or(now)
}

pub(crate) fn run() -> Result<()> {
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
            "{} is resident in the background. Monitored sessions remain active.",
            crate::model::PRODUCT_NAME
        );
        run_background(&mut app)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::monitor_deadline;
    use std::time::{Duration, Instant};

    #[test]
    fn overdue_success_is_ready_immediately() {
        let now = Instant::now();
        assert_eq!(
            monitor_deadline(Some(1_000), Duration::from_secs(480), 601_000, now,),
            now
        );
    }

    #[test]
    fn interval_is_measured_from_success() {
        let now = Instant::now();
        assert_eq!(
            monitor_deadline(Some(1_000), Duration::from_secs(480), 121_000, now,),
            now + Duration::from_secs(360)
        );
    }

    #[test]
    fn missing_success_is_ready_now() {
        let now = Instant::now();
        assert_eq!(
            monitor_deadline(None, Duration::from_secs(480), 1_000, now),
            now
        );
    }
}
