use std::time::Instant;

use super::{App, retry_deadline};
use crate::{
    model::{
        MismatchAction, ProbePlan, ProbeRecord, SessionResumeResult, ThreadInfo, UiEvent, Verdict,
    },
    operations::{Reporter, ResumeMode, ResumeReport, ResumeRun, RunId, Work, spawn_worker},
    probe::run_probe,
    rpc::resume_in_new_session,
    storage::{
        current_timestamp_ms, failed_probe_record, notify_mismatch, persist_probe, short_id,
        truncate,
    },
};

impl App {
    pub(crate) fn start_probe(&mut self, plan: ProbePlan) {
        let Some(parent) = self.parent.clone() else {
            self.status = "Enter selects the parent for p/P".into();
            return;
        };
        self.start_probe_for(parent, plan);
    }

    pub(super) fn start_probe_for(&mut self, parent: ThreadInfo, plan: ProbePlan) {
        let plan = plan.with_astra_audio(self.config.astra_audio_probe);
        let cancel = crate::operations::ProbeCancel::default();
        let work = Work::probe(plan, cancel.clone());
        let Some(id) = self.jobs.begin(parent.clone(), work) else {
            self.already_running(&parent.id);
            return;
        };
        self.probe_errors.remove(&parent.id);
        if plan.label != "auto" {
            self.status = format!("{} probe · {}", plan.label, self.session_label(&parent.id));
        }
        let reporter = Reporter {
            id: id.clone(),
            tx: self.tx.clone(),
        };
        spawn_worker(
            &self.tx,
            "probe",
            move || run_probe(&parent, plan, &reporter, &cancel).map(Box::new),
            move |result| UiEvent::Probe(id, result),
        );
    }

    fn already_running(&mut self, source: &str) {
        let operation = if self
            .jobs
            .for_thread(source)
            .is_some_and(|job| job.resume().is_some())
        {
            "Resume"
        } else {
            "Probe"
        };
        self.status = format!(
            "{operation} already running · {}",
            self.session_label(source)
        );
    }

    pub(super) fn finish_probe(&mut self, id: RunId, result: Result<Box<ProbeRecord>, String>) {
        let Some(job) = self.jobs.finish(&id, false) else {
            return;
        };
        let Work::Probe { plan, cancel, .. } = job.work else {
            return;
        };
        if cancel.check().is_err() {
            return;
        }
        let source = job.source;
        let monitored = self.config.monitored_thread_ids.contains(&source.id);
        let result = result.and_then(|record| {
            if record.parent_thread_id != id.source {
                return Err("received a probe for another session".into());
            }
            let verdict = record.verdict(source.model.as_deref());
            if monitored && matches!(verdict, Verdict::Inconclusive | Verdict::Failed) {
                let reason = record
                    .analysis
                    .as_ref()
                    .map(|a| a.evidence.reason.as_str())
                    .unwrap_or("no conclusive fingerprint");
                return Err(format!("Inconclusive sample · {reason}"));
            }
            Ok((*record, verdict))
        });
        match result {
            Ok((record, verdict)) => {
                let detail = if record.fingerprint_kind == "astra63_audio" {
                    format!("native audio {}", record.audio_verdict)
                } else {
                    record
                        .analysis
                        .as_ref()
                        .map(|a| a.prediction_name.clone())
                        .unwrap_or_else(|| "unscored".into())
                };
                self.record_probe(record);
                self.probe_errors.remove(&source.id);
                self.status = format!(
                    "Probe completed · {} · {detail}",
                    self.session_label(&source.id)
                );
                if monitored {
                    if self.config.retry_attempts.remove(&source.id).is_some() {
                        self.persist_settings();
                    }
                    self.schedule_monitor_from_last_result(&source.id);
                    if verdict == Verdict::Mismatch {
                        self.handle_mismatch(source, &detail);
                    }
                }
            }
            Err(error) => self.probe_failed(&id.source, plan, monitored, &error),
        }
    }

    fn record_probe(&mut self, record: ProbeRecord) {
        self.history_error = persist_probe(&self.history_path, &record)
            .err()
            .map(|error| format!("Probe history save failed · {error:#}"));
        self.probe_history
            .insert(record.parent_thread_id.clone(), record);
    }

    fn probe_failed(&mut self, id: &str, plan: ProbePlan, monitored: bool, error: &str) {
        let error = truncate(error, 500);
        let short = self.session_label(id);
        self.probe_errors.insert(id.to_owned(), error.clone());
        if !monitored {
            self.status = format!("Probe failed · {short} · {error}");
            return;
        }
        let failures = self.config.retry_attempts.entry(id.to_owned()).or_default();
        *failures += 1;
        if let Some(deadline) = retry_deadline(*failures, Instant::now()) {
            self.monitor_next_probes.insert(id.to_owned(), deadline);
            self.status = format!("Monitoring retry {}/3 · {short} · {error}", *failures + 1);
        } else {
            let mut record = failed_probe_record(id, plan.label);
            record.output = error.clone();
            self.record_probe(record);
            self.config.retry_attempts.remove(id);
            self.schedule_monitor_from_last_result(id);
            self.status = format!("MONITORING FAILED after 3 attempts · {short} · {error}");
            notify_mismatch(&self.status);
        }
        self.persist_settings();
    }

    fn handle_mismatch(&mut self, parent: ThreadInfo, detail: &str) {
        let alert = format!(
            "MONITORING MISMATCH · {} · {detail}",
            self.session_label(&parent.id)
        );
        notify_mismatch(&alert);
        if self.config.mismatch_action == MismatchAction::ResumeSession {
            self.start_resume(parent, ResumeMode::NewSession);
        } else {
            self.status = alert;
        }
    }

    pub(crate) fn start_manual_resume(&mut self) {
        let Some(thread) = self.selected_thread().cloned() else {
            self.status = "Select a loaded session first".into();
            return;
        };
        self.start_resume(thread, ResumeMode::History);
    }

    fn start_resume(&mut self, thread: ThreadInfo, mode: ResumeMode) {
        if thread.ephemeral {
            self.status = "Select a persistent session for resume".into();
            return;
        }
        let prior = self.prior_continuations(&thread.id);
        if self.jobs.iter().any(|job| {
            job.resume().is_some()
                && (prior.contains(&job.id.source)
                    || self
                        .prior_continuations(&job.id.source)
                        .contains(&thread.id))
        }) {
            self.status = "A continuation of this session is already resuming".into();
            return;
        }
        let Some(id) = self
            .jobs
            .begin(thread.clone(), Work::Resume(ResumeRun::new(mode)))
        else {
            self.already_running(&thread.id);
            return;
        };
        let socket = self.socket.clone();
        self.status = format!(
            "Resuming · {} · {}",
            self.session_label(&thread.id),
            mode.label()
        );
        let reporter = Reporter {
            id: id.clone(),
            tx: self.tx.clone(),
        };
        spawn_worker(
            &self.tx,
            "resume",
            move || resume_in_new_session(&socket, &thread, mode, &prior, &reporter),
            move |result| UiEvent::Resume(id, result),
        );
    }

    pub(super) fn finish_resume(&mut self, id: RunId, result: Result<SessionResumeResult, String>) {
        let Some(job) = self.jobs.finish(&id, true) else {
            return;
        };
        let Work::Resume(run) = job.work else { return };
        let source = id.source;
        let auto = run.mode == ResumeMode::NewSession;
        let mut report = ResumeReport {
            source: source.clone(),
            destination: run.destination.clone(),
            mode: run.mode,
            elapsed: job.started.elapsed(),
            summary: String::new(),
            failed: result.is_err(),
        };
        match result {
            Ok(resumed) => {
                let target = resumed.new_thread_id;
                report.destination = Some(target.clone());
                self.transfer_session(&source, &target, run.mode, run.transfer_monitor);
                report.summary = format!(
                    "{} · turn {} · {} · o attach",
                    if run.active_source == Some(true) {
                        "source stopped"
                    } else {
                        "source idle"
                    },
                    short_id(&resumed.turn_id),
                    if self.config.monitored_thread_ids.contains(&target) {
                        "monitoring enabled"
                    } else {
                        "monitoring off"
                    }
                );
                self.status = format!("New session {target} · {}", report.summary);
            }
            Err(error) => {
                report.summary = format!("{} · {}", run.label(), truncate(&error, 800));
                let label = if auto { "MISMATCH" } else { "SESSION" };
                self.status = format!(
                    "{label} RESUME FAILED · {} · {}",
                    self.session_label(&source),
                    report.summary
                );
            }
        }
        if auto {
            notify_mismatch(&self.status);
        }
        if let Some(target) = &report.destination {
            self.resumes.insert(target.clone(), report.clone());
            if !self.closing {
                self.start_reload();
            }
        }
        self.resumes.insert(source, report);
    }

    // Apply successful handoffs by ID immediately. A delayed thread/list can
    // refresh metadata, but it must never decide which job moved the cursor.
    pub(super) fn transfer_session(
        &mut self,
        source: &str,
        target: &str,
        mode: ResumeMode,
        transfer: bool,
    ) {
        let highlighted = self.selected_id().map(str::to_owned);
        let follow = highlighted.as_deref() == Some(source) && transfer;
        let parent_follows = self.parent.as_ref().is_some_and(|p| p.id == source)
            || (follow && self.parent.is_none() && mode == ResumeMode::History);
        self.config
            .resume_targets
            .insert(source.to_owned(), target.to_owned());
        self.config.pending_continuations.remove(source);
        self.config.auto_resumed_ms.remove(source);
        if transfer {
            let monitored = &mut self.config.monitored_thread_ids;
            if let Some(index) = monitored.iter().position(|id| id == source) {
                if monitored.iter().any(|id| id == target) {
                    monitored.remove(index);
                } else {
                    monitored[index] = target.to_owned();
                }
            } else if !monitored.iter().any(|id| id == target) {
                monitored.push(target.to_owned());
            }
            self.config.retry_attempts.remove(source);
            self.monitor_next_probes.remove(source);
            self.config.retry_attempts.remove(target);
            if mode == ResumeMode::NewSession {
                self.config
                    .auto_resumed_ms
                    .insert(target.to_owned(), current_timestamp_ms());
            }
            self.schedule_monitor_from_last_result(target);
        }
        if !self.threads.iter().any(|t| t.id == target) {
            self.threads.insert(
                0,
                ThreadInfo {
                    id: target.to_owned(),
                    name: Some(format!("{} · {}", mode.label(), self.session_label(source))),
                    resumed_from: Some(source.to_owned()),
                    ..Default::default()
                },
            );
        }
        if parent_follows {
            self.parent = self.threads.iter().find(|t| t.id == target).cloned();
        }
        self.clamp_selection();
        if follow {
            self.highlight(target);
        } else if let Some(id) = highlighted {
            self.highlight(&id);
        }
        self.persist_settings();
    }
}
