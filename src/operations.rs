//! One owner for each running probe or handoff. A generation belongs to one
//! attempt, even when a retry immediately reuses the same source session.
use std::{
    cell::Cell,
    collections::HashMap,
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, mpsc::Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};

use crate::model::{ProbePlan, ProbeProgress, ProbeStage, ThreadInfo, UiEvent};

pub(crate) const RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunId {
    pub source: String,
    sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResumeMode {
    History,
    NewSession,
}

impl ResumeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::History => "History fork",
            Self::NewSession => "New session",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeStep {
    Connecting,
    Checking,
    Creating { active_source: bool },
    Sending { destination: String },
    Waiting,
    Rechecking,
    Interrupting,
    Verifying,
}

#[derive(Debug)]
pub(crate) struct ResumeRun {
    pub mode: ResumeMode,
    pub step: ResumeStep,
    pub destination: Option<String>,
    pub active_source: Option<bool>,
    pub stage_started: Instant,
    pub transfer_monitor: bool,
}

impl ResumeRun {
    pub fn new(mode: ResumeMode) -> Self {
        Self {
            mode,
            step: ResumeStep::Connecting,
            destination: None,
            active_source: None,
            stage_started: Instant::now(),
            transfer_monitor: true,
        }
    }

    pub fn advance(&mut self, step: ResumeStep, at: Instant) {
        // Rechecking and interrupting are successive parts of step six.
        let checking_before_stop =
            self.step == ResumeStep::Rechecking && step == ResumeStep::Interrupting;
        if step.number() <= self.step.number() && !checking_before_stop {
            return;
        }
        match &step {
            ResumeStep::Creating { active_source } => self.active_source = Some(*active_source),
            ResumeStep::Sending { destination } => self.destination = Some(destination.clone()),
            _ => {}
        }
        self.step = step;
        self.stage_started = at;
    }

    pub fn total(&self) -> usize {
        if self.active_source == Some(false) {
            5
        } else {
            7
        }
    }

    pub fn label(&self) -> &'static str {
        match self.step {
            ResumeStep::Connecting => "connecting",
            ResumeStep::Checking => "checking source",
            ResumeStep::Creating { .. } => match self.mode {
                ResumeMode::History => "forking history",
                ResumeMode::NewSession => "creating session",
            },
            ResumeStep::Sending { .. } => "sending prompt",
            ResumeStep::Waiting => "waiting for first reply",
            ResumeStep::Rechecking => "rechecking source turn",
            ResumeStep::Interrupting => "stopping source turn",
            ResumeStep::Verifying => "verifying stop",
        }
    }
}

impl ResumeStep {
    pub fn number(&self) -> usize {
        match self {
            Self::Connecting => 1,
            Self::Checking => 2,
            Self::Creating { .. } => 3,
            Self::Sending { .. } => 4,
            Self::Waiting => 5,
            Self::Rechecking | Self::Interrupting => 6,
            Self::Verifying => 7,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ResumeReport {
    pub source: String,
    pub destination: Option<String>,
    pub mode: ResumeMode,
    pub elapsed: Duration,
    pub summary: String,
    pub failed: bool,
}

#[derive(Debug)]
pub(crate) enum Work {
    Probe {
        plan: ProbePlan,
        progress: ProbeProgress,
        cancel: ProbeCancel,
    },
    Resume(ResumeRun),
}

impl Work {
    pub fn probe(plan: ProbePlan, cancel: ProbeCancel) -> Self {
        Self::Probe {
            plan,
            progress: ProbeProgress {
                stage: ProbeStage::Preparing,
                total: plan.samples,
                message: format!("preparing {} probe", plan.label),
                ..Default::default()
            },
            cancel,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Job {
    pub id: RunId,
    pub source: ThreadInfo,
    pub started: Instant,
    pub work: Work,
}

impl Job {
    pub fn resume(&self) -> Option<&ResumeRun> {
        match &self.work {
            Work::Resume(resume) => Some(resume),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Jobs {
    sequence: u64,
    active: HashMap<String, Job>,
}

impl Jobs {
    pub fn iter(&self) -> impl Iterator<Item = &Job> {
        self.active.values()
    }

    pub fn len(&self) -> usize {
        self.active.len()
    }

    pub fn for_thread(&self, id: &str) -> Option<&Job> {
        self.active.get(id).or_else(|| {
            self.iter().find(|job| {
                job.resume()
                    .is_some_and(|r| r.destination.as_deref() == Some(id))
            })
        })
    }

    pub fn foreground(&self, selected: Option<&str>) -> Option<&Job> {
        selected.and_then(|id| self.for_thread(id)).or_else(|| {
            self.iter()
                .max_by_key(|job| (job.resume().is_some(), job.id.sequence))
        })
    }

    pub fn next(&self, selected: Option<&str>) -> Option<&str> {
        let after = selected
            .and_then(|id| self.for_thread(id))
            .map_or(0, |job| job.id.sequence);
        self.iter()
            .min_by_key(|job| (job.id.sequence <= after, job.id.sequence))
            .map(|job| job.id.source.as_str())
    }

    pub fn begin(&mut self, source: ThreadInfo, work: Work) -> Option<RunId> {
        if self.for_thread(&source.id).is_some() {
            return None;
        }
        self.sequence += 1;
        let id = RunId {
            source: source.id.clone(),
            sequence: self.sequence,
        };
        self.active.insert(
            id.source.clone(),
            Job {
                id: id.clone(),
                started: Instant::now(),
                source,
                work,
            },
        );
        Some(id)
    }

    pub fn current(&mut self, id: &RunId) -> Option<&mut Work> {
        self.active
            .get_mut(&id.source)
            .filter(|job| job.id == *id)
            .map(|job| &mut job.work)
    }

    pub fn finish(&mut self, id: &RunId, resume: bool) -> Option<Job> {
        let job = self.active.get(&id.source)?;
        if job.id != *id || job.resume().is_some() != resume {
            return None;
        }
        self.active.remove(&id.source)
    }

    pub fn unmonitor(&mut self, id: &str) {
        for job in self.active.values_mut() {
            if let Work::Resume(run) = &mut job.work
                && (job.id.source == id || run.destination.as_deref() == Some(id))
            {
                run.transfer_monitor = false;
            }
        }
    }

    pub fn cancel_probes(&self) {
        for job in self.iter() {
            if let Work::Probe { cancel, .. } = &job.work {
                cancel.cancel();
            }
        }
    }
}

// Closing a UI must wake a probe blocked on socket.read() so the worker can
// drop its private snapshot server. Never shut down the source daemon.
#[derive(Debug, Default, Clone)]
pub(crate) struct ProbeCancel(Arc<Mutex<ProbeConnection>>);

#[derive(Debug, Default)]
struct ProbeConnection {
    cancelled: bool,
    socket: Option<UnixStream>,
}

impl ProbeCancel {
    pub fn check(&self) -> Result<()> {
        ensure!(!self.0.lock().unwrap().cancelled, "probe cancelled");
        Ok(())
    }

    pub fn watch(&self, socket: &UnixStream) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        ensure!(!state.cancelled, "probe cancelled");
        state.socket = Some(socket.try_clone()?);
        Ok(())
    }

    pub fn cancel(&self) {
        let mut state = self.0.lock().unwrap();
        state.cancelled = true;
        if let Some(socket) = state.socket.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

pub(crate) struct Reporter {
    pub id: RunId,
    pub tx: Sender<UiEvent>,
}

impl Reporter {
    pub fn resume(&self, step: ResumeStep) {
        let _ = self
            .tx
            .send(UiEvent::ResumeStep(self.id.clone(), step, Instant::now()));
    }

    pub fn probe(&self, progress: ProbeProgress) {
        let _ = self.tx.send(UiEvent::Progress(self.id.clone(), progress));
    }
}

thread_local! {
    static REPORTING_PANIC: Cell<bool> = const { Cell::new(false) };
}

// The default hook prints even for caught panics, which corrupts a raw
// terminal. Only suppress it inside a worker that reports its error to the UI.
pub(crate) fn install_worker_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !REPORTING_PANIC.get() {
            previous(info);
        }
    }));
}

// Always deliver a terminal event, including failed spawns and unwinding
// workers. Otherwise a failed operation could block this session forever.
pub(crate) fn spawn_worker<T>(
    tx: &Sender<UiEvent>,
    name: &'static str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
    finish: impl FnOnce(Result<T, String>) -> UiEvent + Clone + Send + 'static,
) {
    let sender = tx.clone();
    let complete = finish.clone();
    let worker = thread::Builder::new().name(name.into()).spawn(move || {
        REPORTING_PANIC.set(true);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .map_err(|payload| {
                let message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown error");
                format!("{name} worker panicked · {message}")
            })
            .and_then(|result| result.map_err(|error| format!("{error:#}")));
        REPORTING_PANIC.set(false);
        let _ = sender.send(complete(result));
    });
    if let Err(error) = worker {
        let _ = tx.send(finish(Err(format!("Cannot start {name}: {error}"))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_probe_wakes_a_blocked_socket_and_rejects_new_connections() {
        use std::io::Read;
        let cancel = ProbeCancel::default();
        let (mut client, _peer) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        cancel.watch(&client).unwrap();
        let task = thread::spawn(move || client.read(&mut [0; 1]));
        cancel.cancel();
        assert_eq!(task.join().unwrap().unwrap(), 0);
        assert!(cancel.check().is_err());
        assert!(cancel.watch(&UnixStream::pair().unwrap().0).is_err());
    }

    #[test]
    fn worker_unwind_delivers_an_error_instead_of_losing_a_slot() {
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_worker(
            &tx,
            "controlled",
            || panic!("test unwind"),
            UiEvent::Threads,
        );
        let UiEvent::Threads(Err(error)) = rx.recv_timeout(Duration::from_secs(2)).unwrap() else {
            panic!("expected failure event")
        };
        assert!(error.contains("test unwind"));
    }
}
