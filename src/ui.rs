mod activity;
mod overlays;
pub(crate) use overlays::handle_config_key;

use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};

use crate::{
    app::App,
    model::{Activity, FocusPane, ProbeRecord, ProbeStage, ThreadInfo, Verdict},
    storage::{relative_time, truncate},
};

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let area = frame.area();
    let [monitor, body, footer] = Layout::vertical([
        Constraint::Length(if area.height < 13 { 4 } else { 5 }),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(area);
    activity::draw_monitor(frame, app, monitor);

    let wide = area.width >= 138;
    let narrow = area.width < 76;
    let [lists, details] = if narrow {
        let height = if body.height >= 13 {
            (body.height / 2).max(6)
        } else {
            body.height
        };
        Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(body)
    } else {
        Layout::horizontal([
            Constraint::Percentage(if wide { 49 } else { 42 }),
            Constraint::Min(0),
        ])
        .areas(body)
    };
    let left = if wide {
        Layout::horizontal([Constraint::Percentage(43), Constraint::Percentage(57)]).areas(lists)
    } else if app.focus_pane == FocusPane::Monitoring {
        [lists, Rect::default()]
    } else {
        [Rect::default(), lists]
    };
    draw_lists(frame, app, left, wide);
    draw_details(frame, app, details);
    draw_footer(frame, app, footer);
    if app.help_open {
        overlays::help(frame);
    }
    if app.config_open {
        overlays::config(frame, app);
    }
    if app.quit_prompt {
        overlays::quit(frame, app);
    }
}

fn draw_lists(frame: &mut ratatui::Frame<'_>, app: &App, left: [Rect; 2], wide: bool) {
    let monitoring_threads = app.monitoring_threads();
    let monitoring_items = monitoring_threads
        .iter()
        .enumerate()
        .map(|(index, thread)| {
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
            let mut lines = vec![
                session_heading(
                    parent_marker,
                    lamp,
                    lamp_style,
                    "".into(),
                    thread,
                    app.activity.get(&thread.id).copied().unwrap_or_default(),
                    &truncate(title, 20),
                ),
                Line::from(vec![
                    Span::styled(
                        app.session_label(&thread.id),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::raw(" "),
                    Span::styled(
                        thread.model.as_deref().unwrap_or("unknown"),
                        Style::default().fg(Color::Gray),
                    ),
                ]),
                Line::from(Span::styled(result_text, lamp_style)),
            ];
            if index + 1 < monitoring_threads.len() {
                lines.push(Line::default());
            }
            ListItem::new(lines)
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
                    " Monitoring · {}{} ",
                    app.config.monitored_thread_ids.len(),
                    if wide { "" } else { "  → Sessions" }
                )),
        )
        .highlight_style(Style::default().bg(Color::Rgb(25, 75, 55)));
    let mut monitoring_state = ListState::default();
    if app.focus_pane == FocusPane::Monitoring && !monitoring_threads.is_empty() {
        monitoring_state.select(Some(app.monitoring_selected));
    }
    frame.render_stateful_widget(monitoring, left[0], &mut monitoring_state);

    let rows = app.session_rows();
    let items = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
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
            let (lamp, lamp_style, result_text) = thread_status(app, thread);
            let expected_model = thread.model.as_deref().unwrap_or("unknown");
            let mut lines = vec![
                session_heading(
                    parent_marker,
                    lamp,
                    lamp_style,
                    tree_prefix,
                    thread,
                    app.activity.get(&thread.id).copied().unwrap_or_default(),
                    title,
                ),
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        app.session_label(&thread.id),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::raw("  "),
                    Span::styled(branch, Style::default().fg(Color::Rgb(130, 145, 175))),
                    Span::raw("  "),
                    Span::styled(expected_model, Style::default().fg(Color::Gray)),
                ]),
                Line::from(vec![Span::raw("  "), Span::styled(result_text, lamp_style)]),
            ];
            if index + 1 < rows.len() {
                lines.push(Line::default());
            }
            ListItem::new(lines)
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
                .title(format!(
                    " Sessions · {}{} ",
                    rows.len(),
                    if wide { "" } else { "  ← Monitoring" }
                )),
        )
        .highlight_style(Style::default().bg(Color::Rgb(25, 55, 95)));
    frame.render_stateful_widget(list, left[1], &mut state);
}

fn draw_details(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    if area.is_empty() {
        return;
    }
    let selected = app.selected_thread();
    let selected_id = app.selected_id();
    let has_activity = selected_id.is_some_and(|id| {
        app.resumes.contains_key(id)
            || app.config.pending_continuations.contains_key(id)
            || app.config.resume_targets.contains_key(id)
            || app
                .jobs
                .for_thread(id)
                .and_then(|job| job.resume())
                .is_some()
            || app.probe_errors.contains_key(id)
    });
    let result_height = if area.height < 11 {
        if has_activity && area.height < 9 {
            0
        } else if has_activity {
            4
        } else {
            area.height
        }
    } else {
        (area.height / 2).clamp(5, 14)
    };
    let right: [Rect; 2] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(result_height)]).areas(area);
    let preview_title = selected
        .map(|thread| {
            let title = thread
                .name
                .as_deref()
                .or_else(|| (!thread.preview.is_empty()).then_some(thread.preview.as_str()))
                .unwrap_or("untitled");
            format!(" Session preview · {} ", truncate(title, 34))
        })
        .unwrap_or_else(|| " Session preview ".into());
    let mut preview_lines = selected_id
        .map(|id| activity::session_activity(app, id))
        .unwrap_or_default();
    if !preview_lines.is_empty() && right[0].height > 8 {
        preview_lines.push(Line::default());
    }
    if app.preview_loading {
        preview_lines.push(Line::from(vec![
            Span::styled(
                spinner_glyph(app.spinner),
                Style::default().fg(Color::Yellow),
            ),
            Span::raw(" loading recent messages..."),
        ]));
    } else if app.preview_messages.is_empty() || app.preview_thread_id.as_deref() != selected_id {
        preview_lines.push(Line::from(Span::styled(
            "No recent messages available",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        // Budget up to two lines per message, retaining the most recent
        // exchange even if older messages were very long.
        let space =
            usize::from(right[0].height.saturating_sub(2)).saturating_sub(preview_lines.len());
        let slots = space.div_ceil(2).max(1);
        let start = app.preview_messages.len().saturating_sub(slots);
        for message in &app.preview_messages[start..] {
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
                Span::styled(
                    truncate(&message.text, usize::from(right[0].width.saturating_sub(8))),
                    Style::default().fg(Color::Gray),
                ),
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

    let result = selected_id.and_then(|id| app.probe_history.get(id));
    let result_lines = render_result_lines(result, app.spinner);
    let result_block = Paragraph::new(result_lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Rgb(55, 70, 100)))
                .title(if result.is_some_and(|record| record.analysis.is_some()) {
                    " Latest probe · confidence rank "
                } else {
                    " Latest probe "
                }),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(result_block, right[1]);
}

fn draw_footer(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    let keys = [
        "←→ panes · ↑↓ move · Enter select · Tab jobs · p partial · P full · R resume · o attach · m monitor · g target · r reload · c config · ? help · q quit",
        "←→ panes · ↑↓ move · Enter select · Tab jobs · p/P probe · R resume · o attach · m monitor · r · c · ? help · q quit",
        "←→ panes · Enter select · Tab jobs · p/P probe · R resume · o attach · m · c · ? · q",
        "←→ · Enter · Tab jobs · p/P · R resume · o attach · m · c · ? · q",
        "←→ Enter Tab p/P R o g m r c ? q",
        "p/P R o m c ? q",
    ].into_iter().find(|line| Line::from(*line).width() <= area.width as usize).unwrap_or("q");
    let (status, style) = if app.closing {
        (
            "Closing · waiting for cleanup and active handoffs · b background",
            Color::Yellow,
        )
    } else if let Some(error) = app.config_error.as_ref().or(app.history_error.as_ref()) {
        (error.as_str(), Color::LightRed)
    } else {
        let color = if app.status.to_ascii_lowercase().contains("failed") {
            Color::LightRed
        } else {
            Color::Gray
        };
        (app.status.as_str(), color)
    };
    let footer_lines = vec![
        Line::from(vec![
            Span::styled("status ", Style::default().fg(Color::DarkGray)),
            Span::styled(status, Style::default().fg(style)),
        ]),
        Line::from(Span::styled(
            if app.closing {
                "b keep running in background"
            } else {
                keys
            },
            Style::default().fg(Color::DarkGray),
        )),
    ];
    frame.render_widget(Paragraph::new(footer_lines), area);
}

pub(crate) fn spinner_glyph(index: usize) -> &'static str {
    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][index % 10]
}

pub(crate) fn stage_color(stage: ProbeStage) -> Color {
    match stage {
        ProbeStage::Verifying => Color::Magenta,
        ProbeStage::Compacting => Color::Blue,
        ProbeStage::Forking => Color::Yellow,
        ProbeStage::Requesting => Color::LightYellow,
        ProbeStage::Sampling => Color::Cyan,
        _ => Color::LightBlue,
    }
}

fn session_heading(
    marker: &'static str,
    lamp: &'static str,
    lamp_style: Style,
    prefix: String,
    thread: &ThreadInfo,
    activity: Activity,
    title: &str,
) -> Line<'static> {
    let style = match activity {
        Activity::Active => Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
        Activity::Idle => {
            Style::default().fg(model_color(thread.model.as_deref().unwrap_or_default()))
        }
        Activity::NotLoaded | Activity::Unknown => Style::default().fg(Color::Rgb(135, 145, 160)),
        Activity::SystemError => Style::default().fg(Color::Red),
    };
    Line::from(vec![
        Span::styled(marker, Style::default().fg(Color::White)),
        Span::raw(" "),
        Span::styled(lamp, lamp_style),
        Span::raw(" "),
        Span::styled(prefix, Style::default().fg(Color::DarkGray)),
        Span::styled(title.to_owned(), style),
    ])
}

#[test]
fn working_and_idle_are_distinct_from_probe_verdict() {
    let thread: ThreadInfo = serde_json::from_str(r#"{"id":"test","model":"gpt"}"#).unwrap();
    for (status, color) in [
        (r#"{"type":"active","activeFlags":[]}"#, Color::White),
        (r#"{"type":"idle"}"#, Color::Cyan),
        (r#"{"type":"notLoaded"}"#, Color::Rgb(135, 145, 160)),
    ] {
        let line = session_heading(
            " ",
            "●",
            Style::default().fg(Color::Red),
            String::new(),
            &thread,
            serde_json::from_str(status).unwrap(),
            "test",
        );
        assert_eq!(line.spans[2].style.fg, Some(Color::Red));
        assert_eq!(line.to_string(), "  ● test");
        assert_eq!(line.spans.last().unwrap().style.fg, Some(color));
    }
}

pub(crate) fn model_color(model: &str) -> Color {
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

pub(crate) fn model_logo(model: &str, frame: usize) -> &'static str {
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

pub(crate) fn thread_status(app: &App, thread: &ThreadInfo) -> (&'static str, Style, String) {
    if let Some(job) = app.jobs.for_thread(&thread.id) {
        return (
            "●",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            activity::job_label(job, &thread.id),
        );
    }
    if thread.model.is_none() && app.monitor_next_probes.contains_key(&thread.id) {
        return (
            "○",
            Style::default().fg(Color::Yellow),
            "waiting for metadata".into(),
        );
    }
    if let Some(attempts) = app.config.retry_attempts.get(&thread.id) {
        return (
            "○",
            Style::default().fg(Color::Yellow),
            format!("retry {}/3 pending", attempts + 1),
        );
    }
    if app.probe_errors.contains_key(&thread.id) && !app.probe_history.contains_key(&thread.id) {
        return (
            "●",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            "probe failed".into(),
        );
    }
    let Some(record) = app.probe_history.get(&thread.id) else {
        if let Some(deadline) = app.monitor_next_probes.get(&thread.id) {
            return (
                "○",
                Style::default().fg(Color::Cyan),
                first_probe_label(deadline.saturating_duration_since(std::time::Instant::now())),
            );
        }
        return (
            "○",
            Style::default().fg(Color::DarkGray),
            "no probe [never]".into(),
        );
    };
    probe_status(record, thread)
}

fn first_probe_label(remaining: std::time::Duration) -> String {
    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
    if seconds == 0 {
        "first probe queued".into()
    } else {
        format!("first probe in {}:{:02}", seconds / 60, seconds % 60)
    }
}

#[test]
fn first_probe_countdown_rounds_up_until_due() {
    use std::time::Duration;
    assert_eq!(
        first_probe_label(Duration::from_secs(600)),
        "first probe in 10:00"
    );
    assert_eq!(
        first_probe_label(Duration::from_millis(1)),
        "first probe in 0:01"
    );
    assert_eq!(first_probe_label(Duration::ZERO), "first probe queued");
}

fn probe_status(record: &ProbeRecord, thread: &ThreadInfo) -> (&'static str, Style, String) {
    if record.fingerprint_kind == "astra63_audio" {
        return match record.audio_verdict.as_str() {
            "heard" => (
                "●",
                Style::default().fg(Color::Green),
                format!("audio heard [{}]", relative_time(record.timestamp_ms)),
            ),
            "unsupported" => (
                "●",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                format!("audio unsupported [{}]", relative_time(record.timestamp_ms)),
            ),
            _ => (
                "●",
                Style::default().fg(Color::Yellow),
                format!(
                    "audio inconclusive [{}]",
                    relative_time(record.timestamp_ms)
                ),
            ),
        };
    }
    let verdict = record.verdict(thread.model.as_deref());
    let style = match verdict {
        Verdict::Match => Style::default().fg(Color::Green),
        Verdict::Inconclusive => Style::default().fg(Color::Yellow),
        _ => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
    };
    let detected = record
        .analysis
        .as_ref()
        .map(|a| a.prediction_name.as_str())
        .unwrap_or("Failed");
    (
        "●",
        style,
        format!("{} [{}]", detected, relative_time(record.timestamp_ms)),
    )
}

fn audio_summary(output: &str) -> String {
    if let Some(start) = output.find('{')
        && let Ok(body) = serde_json::from_str::<serde_json::Value>(&output[start..])
        && let Some(message) = body
            .pointer("/error/message")
            .or_else(|| body.get("message"))
            .and_then(|s| s.as_str())
    {
        return truncate(message, 140);
    }
    truncate(output, 140)
}

pub(crate) fn render_result_lines(
    record: Option<&ProbeRecord>,
    spinner: usize,
) -> Vec<Line<'static>> {
    let Some(record) = record else {
        return vec![
            Line::from(Span::styled(
                "No probe yet",
                Style::default().fg(Color::DarkGray),
            )),
            Line::from("Enter to select this session · p partial · P full"),
        ];
    };
    if record.status == "failed" {
        return vec![
            Line::styled(
                format!("Failed · {}", record.probe_mode),
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ),
            Line::from(format!(
                "{} · {}",
                record.timestamp_text,
                relative_time(record.timestamp_ms)
            )),
            Line::from(truncate(&record.output, 280)),
        ];
    }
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
    if record.fingerprint_kind == "astra63_audio" {
        let (label, color) = match record.audio_verdict.as_str() {
            "heard" => ("heard", Color::Green),
            "unsupported" => ("unsupported", Color::Red),
            _ => ("inconclusive", Color::Yellow),
        };
        return vec![
            Line::from(vec![
                Span::styled(
                    model_logo("gpt-6.3-astra", spinner),
                    Style::default().fg(color),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("Astra 6.3 audio · {label}"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(Span::styled(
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
            )),
            Line::from(Span::styled(
                audio_summary(&record.output),
                Style::default().fg(if label == "heard" { Color::Gray } else { color }),
            )),
            Line::from(Span::styled(
                format!("{} ms · native audio fixture", record.duration_ms),
                Style::default().fg(Color::DarkGray),
            )),
        ];
    }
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

#[test]
fn audio_without_numeric_analysis_has_a_visible_verdict() {
    let thread: ThreadInfo = serde_json::from_str(r#"{"id":"source"}"#).unwrap();
    let mut record = crate::storage::failed_probe_record("source", "partial");
    record.fingerprint_kind = "astra63_audio".into();
    for verdict in ["heard", "unsupported", "inconclusive"] {
        record.audio_verdict = verdict.into();
        assert!(
            probe_status(&record, &thread)
                .2
                .starts_with(&format!("audio {verdict} ["))
        );
    }
}
