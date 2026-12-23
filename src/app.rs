mod tasks;
mod terminal;

pub(crate) use terminal::run;

use anyhow::Result;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

use crate::{
    model::{
        AppConfig, Args, FocusPane, PreviewMessage, ProbePlan, ProbeRecord, SessionRow, ThreadInfo,
        UiEvent,
    },
    operations::{Jobs, ResumeReport, Work, spawn_worker},
    rpc::load_threads,
    sessions::{build_session_rows, load_preview},
    storage::{
        current_timestamp_ms, expand_home, history_path, load_config, load_probe_history,
        save_config,
    },
};

pub(crate) struct App {
    pub(crate) socket: PathBuf,
    pub(crate) session_limit: usize,
    pub(crate) jobs: Jobs,
    pub(crate) resumes: HashMap<String, ResumeReport>,
    pub(crate) probe_errors: HashMap<String, String>,
    pub(crate) reloading: bool,
    reload_again: bool,
    reload_failures: u8,
    index_generation: u64,
    preview_inflight: bool,
    pub(crate) closing: bool,
    pub(crate) config_error: Option<String>,
    pub(crate) history_error: Option<String>,
    next_metadata_refresh: Instant,
    pub(crate) activity: HashMap<String, crate::model::Activity>,
    next_activity_refresh: Option<Instant>,
    pub(crate) explicit_thread: Option<String>,
    pub(crate) config: AppConfig,
    config_file: Option<PathBuf>,
    pub(crate) interval: Duration,
    pub(crate) history_path: PathBuf,
    pub(crate) threads: Vec<ThreadInfo>,
    pub(crate) selected_row: usize,
    pub(crate) monitoring_selected: usize,
    pub(crate) focus_pane: FocusPane,
    pub(crate) parent: Option<ThreadInfo>,
    pub(crate) probe_history: HashMap<String, ProbeRecord>,
    pub(crate) preview_thread_id: Option<String>,
    pub(crate) preview_messages: Vec<PreviewMessage>,
    pub(crate) preview_loading: bool,
    pub(crate) status: String,
    pub(crate) spinner: usize,
    pub(crate) monitor_next_probes: HashMap<String, Instant>,
    pub(crate) auto_cursor: usize,
    pub(crate) help_open: bool,
    pub(crate) config_open: bool,
    pub(crate) config_cursor: usize,
    pub(crate) quit_prompt: bool,
    pub(crate) tx: Sender<UiEvent>,
    pub(crate) rx: Receiver<UiEvent>,
}

impl App {
    pub(crate) fn new(args: Args) -> Result<Self> {
        let mut app = Self::with_config(args, load_config()?, history_path());
        app.config_file = Some(crate::storage::config_path());
        Ok(app)
    }

    fn with_config(args: Args, mut config: AppConfig, history_path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        config.partial_samples = config.partial_samples.clamp(1, 3);
        config.auto_samples = config.auto_samples.clamp(1, 3);
        if let Some(interval_secs) = args.interval_secs {
            config.auto_interval_secs = interval_secs.max(1);
        }
        config.auto_interval_secs = config.auto_interval_secs.max(1);
        let interval = Duration::from_secs(config.auto_interval_secs);
        let mut seen = HashSet::new();
        config
            .monitored_thread_ids
            .retain(|id| !id.is_empty() && seen.insert(id.clone()));
        let probe_history = load_probe_history(&history_path);
        let mut app = Self {
            socket: expand_home(args.socket),
            session_limit: args.session_limit,
            jobs: Jobs::default(),
            resumes: HashMap::new(),
            probe_errors: HashMap::new(),
            reloading: false,
            reload_again: false,
            reload_failures: 0,
            index_generation: 0,
            preview_inflight: false,
            closing: false,
            config_error: None,
            history_error: None,
            next_metadata_refresh: Instant::now(),
            activity: HashMap::new(),
            next_activity_refresh: Some(Instant::now()),
            explicit_thread: args.thread,
            config,
            config_file: None,
            interval,
            history_path,
            threads: Vec::new(),
            selected_row: 0,
            monitoring_selected: 0,
            focus_pane: FocusPane::Sessions,
            parent: None,
            probe_history,
            preview_thread_id: None,
            preview_messages: Vec::new(),
            preview_loading: false,
            status: "Connecting to Codex app-server".into(),
            spinner: 0,
            monitor_next_probes: HashMap::new(),
            auto_cursor: 0,
            help_open: false,
            config_open: false,
            config_cursor: 0,
            quit_prompt: false,
            tx,
            rx,
        };
        let monitored_ids = app.config.monitored_thread_ids.clone();
        app.config
            .retry_attempts
            .retain(|id, attempts| monitored_ids.contains(id) && (1..3).contains(attempts));
        for thread_id in monitored_ids {
            if app.config.retry_attempts.contains_key(&thread_id) {
                app.monitor_next_probes
                    .insert(thread_id, Instant::now() + Duration::from_secs(1));
            } else {
                app.schedule_monitor_from_last_result(&thread_id);
            }
        }
        app
    }

    fn schedule_monitor_from_last_result(&mut self, thread_id: &str) {
        let now = Instant::now();
        let last_result_ms = self
            .probe_history
            .get(thread_id)
            .filter(|record| record.timestamp_ms > 0)
            .map(|record| record.timestamp_ms)
            .or_else(|| self.config.auto_resumed_ms.get(thread_id).copied());
        let due = monitor_deadline(last_result_ms, self.interval, current_timestamp_ms(), now);
        self.monitor_next_probes.insert(thread_id.to_owned(), due);
    }

    pub(crate) fn start_reload(&mut self) {
        if self.reloading {
            self.reload_again = true;
            return;
        }
        self.reloading = true;
        let socket = self.socket.clone();
        self.next_metadata_refresh = Instant::now() + Duration::from_secs(10);
        let limit = self.session_limit;
        let mut required = self.config.monitored_thread_ids.clone();
        for id in self
            .explicit_thread
            .iter()
            .chain(self.parent.iter().map(|p| &p.id))
            .chain(self.jobs.iter().map(|j| &j.id.source))
            .chain(self.config.pending_continuations.values())
        {
            if !required.contains(id) {
                required.push(id.clone());
            }
        }
        spawn_worker(
            &self.tx,
            "sessions",
            move || load_threads(&socket, limit, &required),
            UiEvent::Threads,
        );
    }

    fn apply_threads(&mut self, mut threads: Vec<ThreadInfo>) {
        let selection = self.selected_id().map(str::to_owned);
        let initial = self.explicit_thread.take();
        // A list request may have started before a handoff or a new job.
        for old in &self.threads {
            if (self.jobs.for_thread(&old.id).is_some()
                || self.config.monitored_thread_ids.contains(&old.id)
                || self.parent.as_ref().is_some_and(|p| p.id == old.id))
                && !threads.iter().any(|t| t.id == old.id)
            {
                threads.push(old.clone());
            }
        }
        if let Some(id) = &initial
            && !threads.iter().any(|t| t.id == *id)
        {
            threads.insert(
                0,
                ThreadInfo {
                    id: id.clone(),
                    name: Some("Explicit parent thread".into()),
                    ..Default::default()
                },
            );
        }
        self.index_generation = self.index_generation.wrapping_add(1);
        self.threads = threads;
        if let Some(id) = initial
            .as_deref()
            .or_else(|| self.parent.as_ref().map(|p| p.id.as_str()))
        {
            self.parent = self.threads.iter().find(|t| t.id == id).cloned();
        }
        self.clamp_selection();
        if let Some(id) = initial.or(selection) {
            self.highlight(&id);
        }
        self.preview_thread_id = None;
        self.activity
            .retain(|id, _| self.threads.iter().any(|t| &t.id == id));
        if self.next_activity_refresh.is_some() {
            self.next_activity_refresh = Some(Instant::now());
        }
    }

    pub(crate) fn selected_id(&self) -> Option<&str> {
        match self.focus_pane {
            FocusPane::Sessions => self.selected_thread().map(|t| t.id.as_str()),
            FocusPane::Monitoring => self
                .config
                .monitored_thread_ids
                .get(self.monitoring_selected)
                .map(String::as_str),
        }
    }

    // UUIDv7 IDs minted within the same minute often share eight digits.
    // Extend by a UUID group only when a visible ID really collides.
    pub(crate) fn session_label(&self, id: &str) -> String {
        for length in [8, 13, 18, 23] {
            let Some(prefix) = id.get(..length) else {
                break;
            };
            let collision = self
                .threads
                .iter()
                .map(|t| &t.id)
                .chain(self.config.monitored_thread_ids.iter())
                .chain(
                    self.jobs
                        .iter()
                        .filter_map(|j| j.resume()?.destination.as_ref()),
                )
                .chain(self.resumes.keys())
                .chain(self.config.pending_continuations.values())
                .any(|other| other != id && other.starts_with(prefix));
            if !collision {
                return prefix.to_owned();
            }
        }
        id.to_owned()
    }

    fn clamp_selection(&mut self) {
        self.selected_row = self
            .selected_row
            .min(self.session_rows().len().saturating_sub(1));
        self.monitoring_selected = self
            .monitoring_selected
            .min(self.config.monitored_thread_ids.len().saturating_sub(1));
    }

    fn highlight(&mut self, id: &str) {
        if let Some(index) = self
            .config
            .monitored_thread_ids
            .iter()
            .position(|s| s == id)
        {
            self.focus_pane = FocusPane::Monitoring;
            self.monitoring_selected = index;
        } else if let Some(index) = self
            .session_rows()
            .iter()
            .position(|row| self.threads[row.thread_index].id == id)
        {
            self.focus_pane = FocusPane::Sessions;
            self.selected_row = index;
        }
    }

    fn jump_to_replacement(&mut self) {
        let Some(source) = self.selected_id() else {
            return;
        };
        let Some(id) = self
            .config
            .pending_continuations
            .get(source)
            .or_else(|| self.config.resume_targets.get(source))
            .cloned()
        else {
            self.status = "No continuation for this session".into();
            return;
        };
        if !self.threads.iter().any(|t| t.id == id) {
            self.threads.insert(
                0,
                ThreadInfo {
                    id: id.clone(),
                    name: Some("Continuation".into()),
                    ..Default::default()
                },
            );
        }
        self.highlight(&id);
        self.status = format!("Selected {id} · o attach");
    }

    fn next_job(&mut self) {
        if let Some(id) = self.jobs.next(self.selected_id()).map(str::to_owned) {
            self.highlight(&id);
        } else {
            self.status = "No active operations".into();
        }
    }

    pub(crate) fn maybe_start_auto_probe(&mut self) {
        if self.closing || self.quit_prompt {
            return;
        }
        if !self.reloading
            && Instant::now() >= self.next_metadata_refresh
            && (self.reload_failures > 0
                || self.config.monitored_thread_ids.iter().any(|id| {
                    !self
                        .threads
                        .iter()
                        .any(|thread| &thread.id == id && thread.model.is_some())
                }))
        {
            self.start_reload();
        }
        if self.config.monitored_thread_ids.is_empty() {
            return;
        }
        // Each probe owns a private app-server. Bound automatic fan-out
        // after startup while leaving manual operations responsive.
        if self
            .jobs
            .iter()
            .filter(|job| matches!(job.work, Work::Probe { .. }))
            .count()
            >= 4
        {
            return;
        }
        let Some(thread_id) = self.next_due_monitor(Instant::now()) else {
            return;
        };
        if let Some(thread) = self
            .threads
            .iter()
            .find(|thread| thread.id == thread_id && thread.model.is_some())
            .cloned()
        {
            self.start_probe_for(thread, ProbePlan::auto(self.config.auto_samples));
        } else {
            self.monitor_next_probes
                .insert(thread_id.clone(), Instant::now() + Duration::from_secs(1));
        }
    }

    fn next_due_monitor(&mut self, now: Instant) -> Option<String> {
        let ids = self.config.monitored_thread_ids.clone();
        let due_index = (0..ids.len())
            .map(|offset| (self.auto_cursor.wrapping_add(offset)) % ids.len())
            .find(|index| {
                let thread_id = &ids[*index];
                self.jobs.for_thread(thread_id).is_none()
                    && self
                        .monitor_next_probes
                        .get(thread_id)
                        .is_none_or(|deadline| now >= *deadline)
            });
        let index = due_index?;
        let thread_id = ids[index].clone();
        self.auto_cursor = (index + 1) % ids.len();
        Some(thread_id)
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
                        resumed_from: None,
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
            self.jobs.unmonitor(&selected_id);
            self.config.auto_resumed_ms.remove(&selected_id);
            self.config.retry_attempts.remove(&selected_id);
            self.monitor_next_probes.remove(&selected_id);
            self.status = format!(
                "Removed {} from Monitoring",
                self.session_label(&selected_id)
            );
        } else {
            self.config.monitored_thread_ids.push(selected_id.clone());
            self.schedule_monitor_from_last_result(&selected_id);
            self.status = format!("Added {} to Monitoring", self.session_label(&selected_id));
        }
        self.persist_settings();
        self.clamp_selection();
        if self.selected_id().is_none() {
            self.highlight(&selected_id);
        }
    }

    fn persist_settings(&mut self) {
        if let Some(path) = &self.config_file
            && let Err(error) = save_config(path, &self.config)
        {
            self.config_error = Some(format!("Configuration save failed · {error:#}"));
        } else {
            self.config_error = None;
        }
    }

    pub(crate) fn save_config_status(&mut self) {
        let interval = Duration::from_secs(self.config.auto_interval_secs.max(1));
        if interval != self.interval {
            self.interval = interval;
            for thread_id in self.config.monitored_thread_ids.clone() {
                if !self.config.retry_attempts.contains_key(&thread_id) {
                    self.schedule_monitor_from_last_result(&thread_id);
                }
            }
        }
        self.persist_settings();
        self.status = self
            .config_error
            .clone()
            .unwrap_or_else(|| "Configuration saved".into());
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
            FocusPane::Monitoring => self.config.monitored_thread_ids.len(),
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
            self.preview_thread_id = None;
            self.preview_messages.clear();
            self.preview_loading = false;
            return;
        };
        if self.preview_thread_id.as_deref() != Some(thread.id.as_str()) {
            self.preview_thread_id = Some(thread.id.clone());
            self.preview_messages.clear();
            self.preview_loading = true;
        }
        // Coalesce rapid navigation. Only one file reader can be in flight.
        if !self.preview_loading || self.preview_inflight {
            return;
        }
        self.preview_inflight = true;
        let history_path = self.history_path.clone();
        let thread_id = thread.id.clone();
        spawn_worker(
            &self.tx,
            "preview",
            move || load_preview(&thread, &history_path).map(Box::new),
            move |result| UiEvent::Preview { thread_id, result },
        );
    }

    fn refresh_activity(&mut self) {
        if self.threads.is_empty()
            || self
                .next_activity_refresh
                .is_none_or(|due| Instant::now() < due)
        {
            return;
        }
        self.next_activity_refresh = None;
        let ids = self
            .threads
            .iter()
            .map(|t| t.id.clone())
            .collect::<Vec<_>>();
        let socket = self.socket.clone();
        let generation = self.index_generation;
        spawn_worker(
            &self.tx,
            "activity",
            move || crate::rpc::load_activity(&socket, &ids),
            move |states| UiEvent::Activity(generation, states),
        );
    }

    pub(crate) fn poll_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Activity(generation, states) => {
                    if generation != self.index_generation {
                        self.next_activity_refresh = Some(Instant::now());
                        continue;
                    }
                    if let Ok(states) = states {
                        self.activity = states.into_iter().collect();
                    }
                    self.next_activity_refresh = Some(Instant::now() + Duration::from_secs(3));
                }
                UiEvent::Threads(result) => {
                    self.reloading = false;
                    match result {
                        Ok(threads) => {
                            let initial = self.threads.is_empty();
                            self.reload_failures = 0;
                            self.apply_threads(threads);
                            if initial
                                || self.status == "Reloading sessions"
                                || self.status.starts_with("Session reload failed")
                            {
                                self.status = format!("{} sessions loaded", self.threads.len());
                            }
                        }
                        Err(error) => {
                            self.reload_failures = self.reload_failures.saturating_add(1);
                            let seconds = (1u64 << self.reload_failures.min(5)).min(30);
                            self.next_metadata_refresh =
                                Instant::now() + Duration::from_secs(seconds);
                            self.status =
                                format!("Session reload failed · retry in {seconds}s · {error}");
                        }
                    }
                    if std::mem::take(&mut self.reload_again) && !self.closing {
                        self.start_reload();
                    }
                }
                UiEvent::Preview { thread_id, result } => {
                    self.preview_inflight = false;
                    if self.preview_thread_id.as_deref() != Some(thread_id.as_str()) {
                        continue;
                    }
                    self.preview_loading = false;
                    match result {
                        Ok(data) => {
                            self.preview_messages = data.messages;
                            if let Some(record) = data.recent_probe
                                && record.parent_thread_id == thread_id
                                && self.probe_history.get(&thread_id).is_none_or(|current| {
                                    record.timestamp_ms > current.timestamp_ms
                                })
                            {
                                self.probe_history.insert(thread_id, record);
                            }
                        }
                        Err(error) => self.status = format!("Preview failed · {error}"),
                    }
                }
                UiEvent::Progress(id, update) => {
                    if let Some(Work::Probe { progress, .. }) = self.jobs.current(&id) {
                        *progress = update;
                    }
                }
                UiEvent::Probe(id, result) => self.finish_probe(id, result),
                UiEvent::ResumeStep(id, step, at) => {
                    if let Some(Work::Resume(run)) = self.jobs.current(&id) {
                        let prior = run.destination.is_some();
                        run.advance(step, at);
                        if !prior && let Some(target) = &run.destination {
                            // A destination can be live even when its ACK or the
                            // stop confirmation never reaches this process.
                            self.config
                                .pending_continuations
                                .insert(id.source, target.clone());
                            self.persist_settings();
                        }
                    }
                }
                UiEvent::Resume(id, result) => self.finish_resume(id, result),
            }
        }
    }

    fn prior_continuations(&self, source: &str) -> Vec<String> {
        // Older versions only recorded the source ID in the first message.
        let mut ids = vec![source.to_owned()];
        let mut index = 0;
        while index < ids.len() {
            let parent = ids[index].clone();
            let prompt = crate::rpc::session_resume_prompt(&parent);
            let candidates = self
                .config
                .resume_targets
                .get(&parent)
                .into_iter()
                .chain(self.config.pending_continuations.get(&parent))
                .chain(
                    self.threads
                        .iter()
                        .filter(|t| {
                            t.resumed_from.as_ref() == Some(&parent) || t.preview.trim() == prompt
                        })
                        .map(|t| &t.id),
                );
            for id in candidates {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            index += 1;
        }
        ids.remove(0);
        ids
    }

    pub(crate) fn select_parent(&mut self) {
        if let Some(thread) = self.selected_thread().cloned() {
            self.parent = Some(thread.clone());
            self.status = format!("Parent selected: {}", self.session_label(&thread.id));
        }
    }
}

fn retry_deadline(failures: usize, now: Instant) -> Option<Instant> {
    (failures < 3).then(|| now + Duration::from_secs(1))
}

fn monitor_deadline(
    last_result_ms: Option<u64>,
    interval: Duration,
    now_ms: u64,
    now: Instant,
) -> Instant {
    last_result_ms
        .filter(|timestamp_ms| *timestamp_ms > 0)
        .map(|timestamp_ms| {
            let elapsed = Duration::from_millis(now_ms.saturating_sub(timestamp_ms));
            now.checked_add(interval.saturating_sub(elapsed))
                .unwrap_or_else(|| now + Duration::from_secs(86_400))
        })
        .unwrap_or(now)
}

#[cfg(test)]
mod tests;
