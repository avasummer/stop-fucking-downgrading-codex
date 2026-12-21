use crossterm::event::KeyCode;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap},
};

use crate::{
    app::App,
    model::{FocusPane, PRODUCT_SHORT_NAME, ProbePlan, ProbeRecord, ProbeStage, ThreadInfo},
    storage::{relative_time, schedule_notify_test, short_id, truncate},
};

pub(crate) fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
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

pub(crate) fn handle_config_key(app: &mut App, key: KeyCode) -> bool {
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
            app.config_cursor = (app.config_cursor + 1).min(5);
        }
        KeyCode::Left => adjust_config_value(app, -1),
        KeyCode::Right | KeyCode::Enter => adjust_config_value(app, 1),
        KeyCode::Char('s') => app.save_config_status(),
        _ => {}
    }
    true
}

pub(crate) fn adjust_config_value(app: &mut App, direction: i64) {
    if app.config_cursor == 4 {
        app.status = "Test notification scheduled in 5 seconds".into();
        schedule_notify_test();
        return;
    }
    if app.config_cursor == 5 {
        app.config.astra_audio_probe = !app.config.astra_audio_probe;
        app.save_config_status();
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

pub(crate) fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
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

pub(crate) fn draw_config_overlay(frame: &mut ratatui::Frame<'_>, app: &App) {
    let area = centered_rect(72, 72, frame.area());
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Magenta))
        .title(" Config · ↑↓ select · ←→ change ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(13), Constraint::Length(6)])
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
                "{} seconds after each successful sample",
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
        ListItem::new(vec![
            Line::from(Span::styled(
                "Astra 6.3 audio validation",
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(if app.config.astra_audio_probe {
                "enabled · Astra uses native localAudio"
            } else {
                "disabled · Astra uses numeric fingerprinting"
            }),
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
        Line::from("Each session is probed after this interval from its last successful sample."),
        Line::from(format!(
            "{} sessions currently selected",
            app.config.monitored_thread_ids.len()
        )),
        Line::from(Span::styled(
            "mismatch resume opens a new session and uses the source session ID",
            Style::default().fg(Color::Yellow),
        )),
        Line::from("Astra audio validation can be toggled independently."),
        Line::from("s save · c/Esc close · q exit prompt"),
    ])
    .wrap(Wrap { trim: true });
    frame.render_widget(explanation, sections[1]);
}

pub(crate) fn draw_quit_overlay(frame: &mut ratatui::Frame<'_>, app: &App) {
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

pub(crate) fn progress_ratio(app: &App) -> f64 {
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

pub(crate) fn progress_label(app: &App) -> String {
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

pub(crate) fn spinner_glyph(index: usize) -> &'static str {
    ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][index % 10]
}

pub(crate) fn stage_color(stage: ProbeStage) -> Color {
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
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                format!(
                    "audio inconclusive [{}]",
                    relative_time(record.timestamp_ms)
                ),
            ),
        };
    }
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
                Span::raw("  "),
                Span::styled(mode.to_owned(), Style::default().fg(Color::Gray)),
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
                truncate(record.output.lines().next().unwrap_or(""), 110),
                Style::default().fg(if label == "heard" {
                    Color::Gray
                } else {
                    Color::Red
                }),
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
