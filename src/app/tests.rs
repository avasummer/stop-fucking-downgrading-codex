use super::monitor_deadline;
use crate::model::{ProbePlan, ThreadInfo};
use crate::operations::{ResumeMode, ResumeRun, Work};
use std::time::{Duration, Instant};

#[test]
fn latest_probe_follows_highlight_across_sessions_and_monitoring() {
    use super::{App, AppConfig, Args, FocusPane, UiEvent};
    use clap::Parser;
    use ratatui::{Terminal, backend::TestBackend};

    let mut terminal = Terminal::new(TestBackend::new(160, 44)).unwrap();
    let mut screen = |app: &App| {
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    };
    let history = std::env::temp_dir().join(format!("sfdc-selection-{}.jsonl", std::process::id()));
    let mut app = App::with_config(
        Args::parse_from(["test"]),
        AppConfig::default(),
        history.clone(),
    );
    app.threads = serde_json::from_str(r#"[{"id":"astra"},{"id":"luna"}]"#).unwrap();
    app.select_parent();
    let mut record = crate::storage::failed_probe_record("astra", "astra63-audio");
    record.status = "completed".into();
    record.fingerprint_kind = "astra63_audio".into();
    record.audio_verdict = "heard".into();
    record.output = "audio fixture response".into();
    let finish = |app: &mut App| {
        let run = app
            .jobs
            .begin(
                app.threads[0].clone(),
                Work::probe(ProbePlan::partial(1), Default::default()),
            )
            .unwrap();
        app.tx
            .send(UiEvent::Probe(run, Ok(Box::new(record.clone()))))
            .unwrap();
        app.poll_events();
    };
    finish(&mut app);
    assert!(screen(&app).contains("audio fixture response"));

    app.move_selection(1);
    let empty = screen(&app);
    assert!(empty.contains("No probe yet"));
    assert!(!empty.contains("audio fixture response"));
    finish(&mut app);
    assert!(screen(&app).contains("No probe yet"));

    app.config.monitored_thread_ids = vec!["astra".into(), "luna".into()];
    app.focus_pane = FocusPane::Monitoring;
    assert!(screen(&app).contains("audio fixture response"));
    app.move_selection(1);
    assert!(screen(&app).contains("No probe yet"));
    std::fs::remove_file(history).unwrap();
}

#[test]
fn delayed_preview_cannot_replace_a_newer_probe_or_restore_a_cleared_selection() {
    use super::{App, AppConfig, Args, UiEvent};
    use crate::model::PreviewData;
    use clap::Parser;
    let mut app = App::with_config(
        Args::parse_from(["test"]),
        AppConfig::default(),
        Default::default(),
    );
    let mut record = crate::storage::failed_probe_record("astra", "partial");
    record.timestamp_ms = 200;
    app.probe_history.insert("astra".into(), record.clone());
    app.preview_thread_id = Some("astra".into());
    let preview = |app: &mut App, time| {
        let mut stored = record.clone();
        stored.timestamp_ms = time;
        app.tx
            .send(UiEvent::Preview {
                thread_id: "astra".into(),
                result: Ok(Box::new(PreviewData {
                    messages: vec![],
                    recent_probe: Some(stored),
                })),
            })
            .unwrap();
        app.poll_events();
    };
    preview(&mut app, 100);
    assert_eq!(app.probe_history["astra"].timestamp_ms, 200);
    preview(&mut app, 300);
    assert_eq!(app.probe_history["astra"].timestamp_ms, 300);
    app.ensure_preview();
    preview(&mut app, 400);
    assert!(app.preview_thread_id.is_none());
    assert_eq!(app.probe_history["astra"].timestamp_ms, 300);
}

#[test]
fn resume_selects_the_replacement_in_monitoring_and_excludes_duplicate_probes() {
    use super::{App, AppConfig, Args, FocusPane, UiEvent};
    use clap::Parser;
    let mut app = App::with_config(
        Args::parse_from(["test", "--thread", "old"]),
        AppConfig {
            monitored_thread_ids: vec!["first".into(), "new".into()],
            ..Default::default()
        },
        Default::default(),
    );
    app.apply_threads(serde_json::from_str(r#"[{"id":"old"},{"id":"first"}]"#).unwrap());
    app.transfer_session("old", "new", ResumeMode::History, true);
    app.tx
        .send(UiEvent::Threads(Ok(serde_json::from_str(
            r#"[{"id":"old"},{"id":"new"},{"id":"first"}]"#,
        )
        .unwrap())))
        .unwrap();
    app.poll_events();
    assert_eq!(app.focus_pane, FocusPane::Monitoring);
    assert_eq!(app.selected_thread().unwrap().id, "new");
    assert_eq!(app.parent.as_ref().unwrap().id, "new");
    assert!(app.explicit_thread.is_none());
    app.jobs
        .begin(
            app.selected_thread().unwrap().clone(),
            Work::Resume(ResumeRun::new(ResumeMode::History)),
        )
        .unwrap();
    app.auto_cursor = 1;
    assert_eq!(
        app.next_due_monitor(Instant::now()).as_deref(),
        Some("first")
    );
}

#[test]
fn prior_continuations_follow_forks_and_id_prompts_without_looping() {
    use super::{App, AppConfig, Args};
    use clap::Parser;
    let mut app = App::with_config(
        Args::parse_from(["test"]),
        AppConfig::default(),
        Default::default(),
    );
    app.threads = serde_json::from_value(serde_json::json!([
        {"id":"manual","preview":"original request"},
        {"id":"auto","preview":crate::rpc::session_resume_prompt("manual")},
        {"id":"other","forkedFromId":"original"}
    ]))
    .unwrap();
    app.threads[0].resumed_from = Some("original".into());
    app.config
        .resume_targets
        .insert("auto".into(), "latest".into());
    app.config
        .resume_targets
        .insert("latest".into(), "original".into());
    assert_eq!(
        app.prior_continuations("original"),
        ["manual", "auto", "latest"]
    );
}

#[test]
fn automatic_replacement_keeps_first_deadline_after_restart() {
    use super::{App, AppConfig, Args};
    use clap::Parser;
    let id = "replacement".to_owned();
    let config = AppConfig {
        monitored_thread_ids: vec![id.clone()],
        auto_resumed_ms: [(id.clone(), super::current_timestamp_ms())].into(),
        ..Default::default()
    };
    let restored = serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
    let mut app = App::with_config(
        Args::parse_from(["test", "--interval-secs", "600"]),
        restored,
        Default::default(),
    );
    assert_eq!(
        app.next_due_monitor(Instant::now() + Duration::from_secs(590)),
        None
    );
    assert_eq!(
        app.next_due_monitor(Instant::now() + Duration::from_secs(601)),
        Some(id)
    );
}

#[test]
fn monitor_exhausts_retries_then_waits_even_after_reload() {
    use super::{App, AppConfig, Args, UiEvent};
    use clap::Parser;
    let id = "test-monitor".to_owned();
    let history = std::env::temp_dir().join(format!(
        "sfdc-{}-{}.jsonl",
        std::process::id(),
        super::current_timestamp_ms()
    ));
    let make_app = || {
        App::with_config(
            Args::parse_from(["test", "--interval-secs", "600"]),
            AppConfig {
                monitored_thread_ids: vec![id.clone()],
                ..Default::default()
            },
            history.clone(),
        )
    };
    let mut app = make_app();
    for attempt in 1..=3 {
        let due = app.monitor_next_probes[&id];
        assert_eq!(app.next_due_monitor(due), Some(id.clone()));
        let run = app
            .jobs
            .begin(
                ThreadInfo {
                    id: id.clone(),
                    ..Default::default()
                },
                Work::probe(ProbePlan::auto(1), Default::default()),
            )
            .unwrap();
        assert_eq!(app.next_due_monitor(due), None);
        let before = Instant::now();
        app.tx
            .send(UiEvent::Probe(run, Err("timeout".into())))
            .unwrap();
        app.poll_events();
        assert_eq!(
            app.next_due_monitor(before + Duration::from_millis(900)),
            None
        );
        if attempt < 3 {
            assert_eq!(app.config.retry_attempts[&id], attempt);
            assert!(app.monitor_next_probes[&id] <= Instant::now() + Duration::from_secs(1));
        }
    }
    assert!(app.config.retry_attempts.is_empty());
    assert_eq!(app.probe_history[&id].status, "failed");
    let mut reloaded = make_app();
    std::fs::remove_file(history).unwrap();
    for state in [&mut app, &mut reloaded] {
        assert_eq!(
            state.next_due_monitor(Instant::now() + Duration::from_secs(590)),
            None
        );
        assert_eq!(
            state.next_due_monitor(Instant::now() + Duration::from_secs(601)),
            Some(id.clone())
        );
    }
}

#[test]
fn transient_failures_only_schedule_two_retries() {
    let now = Instant::now();
    for failures in [1, 2] {
        assert_eq!(
            super::retry_deadline(failures, now),
            Some(now + Duration::from_secs(1))
        );
    }
    assert_eq!(super::retry_deadline(3, now), None);
}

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

mod concurrency {
    use super::*;
    use crate::{
        app::App,
        model::{
            Activity, AppConfig, Args, FocusPane, MismatchAction, ProbeProgress, ProbeStage,
            SessionResumeResult, UiEvent,
        },
        operations::{ResumeStep, RunId},
    };
    use clap::Parser;
    use ratatui::{Terminal, backend::TestBackend};

    fn session(id: &str) -> ThreadInfo {
        ThreadInfo {
            id: id.into(),
            name: Some(format!("test {id}")),
            model: Some("gpt-6.3-astra".into()),
            ..Default::default()
        }
    }

    fn setup() -> App {
        let mut app = App::with_config(
            Args::parse_from(["test", "--socket", "/nonexistent/sfdc-test.sock"]),
            AppConfig::default(),
            Default::default(),
        );
        app.apply_threads(["a", "b", "c"].map(session).to_vec());
        app.select_parent();
        app
    }

    fn resume(app: &mut App, source: &str, target: &str, mode: ResumeMode) -> RunId {
        let id = app
            .jobs
            .begin(session(source), Work::Resume(ResumeRun::new(mode)))
            .unwrap();
        for step in [
            ResumeStep::Checking,
            ResumeStep::Creating {
                active_source: true,
            },
            ResumeStep::Sending {
                destination: target.into(),
            },
            ResumeStep::Waiting,
        ] {
            app.tx
                .send(UiEvent::ResumeStep(id.clone(), step, Instant::now()))
                .unwrap();
        }
        app.poll_events();
        id
    }

    fn finish(app: &mut App, id: RunId, target: &str) {
        // Hold the index request so we can arrange for a stale list to arrive.
        app.reloading = true;
        app.tx
            .send(UiEvent::Resume(
                id,
                Ok(SessionResumeResult {
                    new_thread_id: target.to_owned(),
                    turn_id: "next-turn".into(),
                }),
            ))
            .unwrap();
        app.poll_events();
    }

    fn probe(app: &mut App, source: &str, plan: ProbePlan) -> RunId {
        app.jobs
            .begin(session(source), Work::probe(plan, Default::default()))
            .unwrap()
    }

    fn screen(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| crate::ui::draw(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn reload_and_unrelated_completion_preserve_active_job_and_selection() {
        let mut app = setup();
        let a = resume(&mut app, "a", "target", ResumeMode::History);
        let b = probe(&mut app, "b", ProbePlan::full());
        app.tx
            .send(UiEvent::Progress(
                b.clone(),
                ProbeProgress {
                    stage: ProbeStage::Sampling,
                    current: 2,
                    total: 3,
                    number_count: 142,
                    stream_line: "b-stream".into(),
                    ..Default::default()
                },
            ))
            .unwrap();
        app.tx
            .send(UiEvent::Threads(Ok(["b", "c", "a", "target"]
                .map(session)
                .to_vec())))
            .unwrap();
        app.poll_events();
        assert_eq!(app.selected_id(), Some("a"));
        assert_eq!(app.jobs.len(), 2);
        let text = screen(&app, 120, 28);
        assert!(text.contains("2 running"));
        assert!(text.contains("resuming 5/7"));
        assert!(text.contains("waiting for first reply"));
        assert!(text.contains("120s"));
        assert!(!text.contains("b-stream"));
        app.next_job();
        assert_eq!(app.selected_id(), Some("b"));
        let text = screen(&app, 120, 28);
        assert!(text.contains("142 nums") && text.contains("b-stream"));
        assert_eq!(app.parent.as_ref().unwrap().id, "a");
        app.tx
            .send(UiEvent::Probe(b, Err("network".into())))
            .unwrap();
        app.poll_events();
        assert_eq!(app.jobs.foreground(app.selected_id()).unwrap().id, a);
        assert!(screen(&app, 80, 24).contains("resuming 5/7"));
    }

    #[test]
    fn two_resumes_can_finish_in_reverse_order_without_stealing_focus() {
        let mut app = setup();
        app.config.monitored_thread_ids = vec!["a".into(), "b".into()];
        app.highlight("c");
        app.select_parent();
        let a = resume(&mut app, "a", "dst-a", ResumeMode::NewSession);
        let b = resume(&mut app, "b", "dst-b", ResumeMode::NewSession);
        finish(&mut app, b, "dst-b");
        assert!(app.reload_again);
        assert_eq!(app.config.monitored_thread_ids, ["a", "dst-b"]);
        assert_eq!(app.jobs.len(), 1);
        assert_eq!(app.selected_id(), Some("c"));
        finish(&mut app, a, "dst-a");
        app.apply_threads(["b", "a", "c"].map(session).to_vec());
        assert_eq!(app.config.monitored_thread_ids, ["dst-a", "dst-b"]);
        assert!(app.config.pending_continuations.is_empty());
        assert_eq!(app.selected_id(), Some("c"));
        assert_eq!(app.parent.as_ref().unwrap().id, "c");
        assert_eq!(app.jobs.len(), 0);
        assert_eq!(
            app.next_due_monitor(Instant::now() + Duration::from_secs(895)),
            None
        );
        for src in ["a", "b"] {
            app.highlight(src);
            app.jump_to_replacement();
            assert_eq!(app.focus_pane, FocusPane::Monitoring);
            assert_eq!(app.selected_id(), Some(format!("dst-{src}").as_str()));
        }
    }

    #[test]
    fn removal_during_handoff_does_not_revive_monitoring() {
        let mut app = setup();
        app.config.monitored_thread_ids.push("a".into());
        app.highlight("a");
        let run = resume(&mut app, "a", "x", ResumeMode::NewSession);
        app.toggle_monitoring();
        assert!(app.config.monitored_thread_ids.is_empty());
        finish(&mut app, run, "x");
        assert!(app.config.monitored_thread_ids.is_empty());
        assert!(app.monitor_next_probes.is_empty());
        assert_eq!(app.config.resume_targets["a"], "x");
        assert!(app.resumes["x"].summary.contains("monitoring off"));
    }

    #[test]
    fn source_and_new_destination_are_exclusive_until_handoff_finishes() {
        let mut app = setup();
        let run = resume(&mut app, "a", "new", ResumeMode::History);
        for id in ["a", "new"] {
            assert!(
                app.jobs
                    .begin(
                        session(id),
                        Work::probe(ProbePlan::full(), Default::default())
                    )
                    .is_none()
            );
            assert!(
                app.jobs
                    .begin(
                        session(id),
                        Work::Resume(ResumeRun::new(ResumeMode::History))
                    )
                    .is_none()
            );
        }
        app.tx
            .send(UiEvent::Resume(run, Err("first reply timeout".into())))
            .unwrap();
        app.reloading = true;
        app.poll_events();
        assert_eq!(app.jobs.len(), 0);
        assert!(app.resumes["a"].failed);
        assert_eq!(app.prior_continuations("a"), ["new"]);
        assert!(app.config.resume_targets.is_empty());
        let restored = App::with_config(
            Args::parse_from(["test"]),
            serde_json::from_str(&serde_json::to_string(&app.config).unwrap()).unwrap(),
            Default::default(),
        );
        assert_eq!(restored.prior_continuations("a"), ["new"]);
        assert!(
            app.jobs
                .begin(
                    session("new"),
                    Work::probe(ProbePlan::full(), Default::default())
                )
                .is_some()
        );
    }

    #[test]
    fn old_attempt_and_wrong_kind_cannot_overwrite_a_new_operation() {
        let mut app = setup();
        let old = probe(&mut app, "a", ProbePlan::partial(1));
        app.tx
            .send(UiEvent::Probe(old.clone(), Err("old".into())))
            .unwrap();
        app.poll_events();
        let new = probe(&mut app, "a", ProbePlan::full());
        app.tx
            .send(UiEvent::Progress(
                old.clone(),
                ProbeProgress {
                    stream_line: "stale".into(),
                    ..Default::default()
                },
            ))
            .unwrap();
        app.tx
            .send(UiEvent::Probe(old, Err("duplicate".into())))
            .unwrap();
        app.tx
            .send(UiEvent::Resume(new.clone(), Err("wrong kind".into())))
            .unwrap();
        app.poll_events();
        let Work::Probe { plan, progress, .. } = app.jobs.current(&new).unwrap() else {
            panic!()
        };
        assert_eq!(*plan, ProbePlan::full());
        assert!(progress.stream_line.is_empty());
        assert_eq!(app.probe_errors["a"], "old");
    }

    #[test]
    fn inconclusive_monitor_result_retries_and_never_starts_a_handoff() {
        let mut app = setup();
        app.config.monitored_thread_ids.push("b".into());
        app.config.mismatch_action = MismatchAction::ResumeSession;
        let run = probe(&mut app, "b", ProbePlan::auto(1));
        let mut record = crate::storage::failed_probe_record("b", "auto");
        record.status = "completed".into();
        record.fingerprint_kind = "astra63_audio".into();
        record.audio_verdict = "inconclusive".into();
        app.finish_probe(run, Ok(Box::new(record)));
        assert_eq!(app.jobs.len(), 0);
        assert_eq!(app.config.retry_attempts["b"], 1);
        assert!(!app.probe_history.contains_key("b"));
        assert_eq!(app.parent.as_ref().unwrap().id, "a");
        let due = app.monitor_next_probes["b"];
        app.config.auto_interval_secs = 1234;
        app.save_config_status();
        assert_eq!(app.monitor_next_probes["b"], due);
    }

    #[test]
    fn a_stale_activity_poll_never_replaces_a_newer_index() {
        let mut app = setup();
        let prior = app.index_generation;
        app.apply_threads(vec![session("a")]);
        app.activity.insert("a".into(), Activity::Active);
        app.tx
            .send(UiEvent::Activity(
                prior,
                Ok(vec![("a".into(), Activity::Idle)]),
            ))
            .unwrap();
        app.poll_events();
        assert_eq!(app.activity["a"], Activity::Active);
    }

    #[test]
    fn compact_sizes_keep_resume_progress_and_idle_clears_stream() {
        let mut app = setup();
        let run = resume(&mut app, "a", "x", ResumeMode::History);
        for (w, h) in [
            (40, 12),
            (60, 20),
            (80, 24),
            (112, 30),
            (138, 28),
            (220, 50),
        ] {
            let txt = screen(&app, w, h);
            assert!(txt.contains("resuming 5/7"), "{w}x{h}");
            assert!(
                txt.lines().last().unwrap().trim_end().ends_with('q')
                    || txt.lines().last().unwrap().trim_end().ends_with("quit")
            );
        }
        app.reloading = true;
        app.tx
            .send(UiEvent::Resume(run, Err("timeout".into())))
            .unwrap();
        app.poll_events();
        let text = screen(&app, 100, 28);
        assert!(text.contains("0 running") && text.contains("0%"));
        assert!(!text.contains("resuming 5/7"));
        assert!(text.contains("Resume failed"));
        app.move_selection(1);
        let text = screen(&app, 100, 28);
        assert!(!text.contains("Resume failed"));
        assert!(text.contains("No probe yet"));
    }

    #[test]
    fn short_ids_extend_only_when_the_prefix_is_ambiguous() {
        let mut app = setup();
        app.apply_threads(
            ["01a29798-1111-abc", "01a29798-2222-def", "12345678-3333"]
                .map(session)
                .to_vec(),
        );
        assert_eq!(app.session_label("01a29798-1111-abc"), "01a29798-1111");
        assert_eq!(app.session_label("12345678-3333"), "12345678");
        let text = screen(&app, 150, 32);
        assert!(text.contains("01a29798-1111") && text.contains("01a29798-2222"));
    }

    #[test]
    fn retry_budget_survives_a_restart_and_ignores_obsolete_entries() {
        let mut app = setup();
        app.config.monitored_thread_ids = vec!["a".into(), "a".into()];
        app.config.retry_attempts = [("a".into(), 2), ("b".into(), 1)].into();
        let mut restored =
            App::with_config(Args::parse_from(["test"]), app.config, Default::default());
        assert_eq!(restored.config.monitored_thread_ids, ["a"]);
        assert_eq!(restored.config.retry_attempts.len(), 1);
        assert_eq!(restored.config.retry_attempts["a"], 2);
        assert!(restored.next_due_monitor(Instant::now()).is_none());
        assert_eq!(
            restored.next_due_monitor(Instant::now() + Duration::from_secs(2)),
            Some("a".into())
        );
    }

    #[test]
    fn a_failed_reload_keeps_the_index_and_recovers_without_interrupting_jobs() {
        let mut app = setup();
        let run = probe(&mut app, "b", ProbePlan::full());
        let before = Instant::now();
        app.tx
            .send(UiEvent::Threads(Err("disconnected".into())))
            .unwrap();
        app.poll_events();
        assert_eq!(app.reload_failures, 1);
        assert!(app.next_metadata_refresh >= before + Duration::from_secs(2));
        assert_eq!(app.threads.len(), 3);
        app.tx
            .send(UiEvent::Threads(Ok(vec![session("b"), session("a")])))
            .unwrap();
        app.poll_events();
        assert_eq!(app.reload_failures, 0);
        assert_eq!(app.selected_id(), Some("a"));
        assert!(app.jobs.current(&run).is_some());
    }

    #[test]
    fn narrow_screen_keeps_both_ids_and_all_config_entries_accessible() {
        let mut app = setup();
        let source = "01a29ceb-f4c6-source";
        let target = "01a29ceb-ff5c-dest";
        app.apply_threads(vec![session(source)]);
        app.highlight(source);
        resume(&mut app, source, target, ResumeMode::NewSession);
        let text = screen(&app, 80, 24);
        let headline = text.lines().nth(1).unwrap();
        assert!(headline.contains("01a29ceb-f4c6 → 01a29ceb-ff5c"));
        app.config_open = true;
        for (i, label) in [
            "Partial",
            "Monitoring samples",
            "Monitoring interval",
            "Mismatch",
            "Test notify",
            "Astra 6.3 audio",
        ]
        .iter()
        .enumerate()
        {
            app.config_cursor = i;
            assert!(screen(&app, 42, 10).contains(label));
        }
        app.config_open = false;
        app.quit_prompt = true;
        let quit = screen(&app, 52, 12);
        assert!(
            quit.contains("Keep monitoring")
                && quit.contains("Close and cancel")
                && quit.contains("Esc")
        );
        app.quit_prompt = false;
        app.help_open = true;
        assert!(screen(&app, 80, 24).contains("Next running job"));
    }

    #[test]
    fn a_failed_history_write_survives_an_unrelated_configuration_save() {
        let mut app = setup();
        let run = probe(&mut app, "a", ProbePlan::full());
        let mut record = crate::storage::failed_probe_record("a", "full");
        record.status = "completed".into();
        record.fingerprint_kind = "astra63_audio".into();
        record.audio_verdict = "heard".into();
        app.finish_probe(run, Ok(Box::new(record)));
        app.save_config_status();
        assert!(screen(&app, 120, 30).contains("Probe history save failed"));
        assert!(app.probe_history.contains_key("a"));
    }
}
