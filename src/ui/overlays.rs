use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};

use crate::{app::App, storage::schedule_notify_test};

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
        KeyCode::Left | KeyCode::Right if app.config_cursor == 4 => {}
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
        }
        1 => {
            app.config.auto_samples = if direction < 0 {
                app.config.auto_samples.saturating_sub(1).max(1)
            } else {
                (app.config.auto_samples + 1).min(3)
            };
        }
        2 => {
            let interval = app.config.auto_interval_secs.min(86_400) as i64 + direction * 60;
            app.config.auto_interval_secs = interval.clamp(60, 86_400) as u64;
        }
        3 => app.config.mismatch_action = app.config.mismatch_action.next(),
        _ => {}
    }
    app.save_config_status();
}

fn panel(frame: &mut Frame<'_>, width: u16, height: u16, title: &str, color: Color) -> Rect {
    let full = frame.area();
    let width = width.min(full.width);
    let height = height.min(full.height);
    let area = Rect::new(
        full.x + (full.width - width) / 2,
        full.y + (full.height - height) / 2,
        width,
        height,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            title,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(color))
        .style(Style::default().bg(Color::Rgb(17, 22, 35)));
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    inner
}

pub(super) fn config(frame: &mut Frame<'_>, app: &App) {
    let inner = panel(
        frame,
        72,
        20,
        " Config · ↑↓ select · ←→ change ",
        Color::LightMagenta,
    );
    let compact = inner.height < 16 || inner.width < 48;
    let cfg = &app.config;
    let rows = [
        (
            "Partial samples",
            cfg.partial_samples.to_string(),
            "p uses this many numeric samples. P always requests three.",
        ),
        (
            "Monitoring samples",
            cfg.auto_samples.to_string(),
            "Number of numeric samples for each monitoring check.",
        ),
        (
            "Monitoring interval",
            format!("{}s", cfg.auto_interval_secs),
            "Each session counts from its own last successful check.",
        ),
        (
            "Mismatch action",
            cfg.mismatch_action.label().into(),
            "Resume also notifies. It creates a new session using the source ID.",
        ),
        (
            "Test notify",
            "Enter · 5s".into(),
            "Press Enter to send a test notification after five seconds.",
        ),
        (
            "Astra 6.3 audio",
            if cfg.astra_audio_probe { "on" } else { "off" }.into(),
            "On sends one native audio clip. Off uses numeric samples.",
        ),
    ];
    let help_height = if inner.height >= 10 {
        3
    } else {
        u16::from(inner.height >= 7)
    };
    let [list_area, help_area] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(help_height)]).areas(inner);
    let mut state = ListState::default().with_selected(Some(app.config_cursor));
    let items = rows.iter().enumerate().map(|(index, (name, value, _))| {
        let value = if index == 3 && inner.width < 58 && value.len() > 15 {
            "resume"
        } else {
            value
        };
        let label = if inner.width < 36 {
            [
                "Partial", "Samples", "Interval", "Mismatch", "Notify", "Audio",
            ][index]
        } else {
            name
        };
        let padding = (inner.width as usize)
            .saturating_sub(4 + Line::from(label).width() + Line::from(value).width());
        let mut lines = vec![Line::from(vec![
            Span::styled(label.to_string(), Style::default().fg(Color::White)),
            Span::raw(" ".repeat(padding.max(1))),
            Span::styled(
                value.to_string(),
                Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ])];
        if !compact {
            lines.push(Line::default());
        }
        ListItem::new(lines)
    });
    frame.render_stateful_widget(
        List::new(items)
            .highlight_symbol("▸ ")
            .highlight_style(Style::default().bg(Color::Rgb(57, 40, 86))),
        list_area,
        &mut state,
    );
    let mut help = vec![];
    if help_height > 1 {
        help.push(Line::styled(
            rows[app.config_cursor].2,
            Style::default().fg(Color::Gray),
        ));
    }
    help.push(Line::styled(
        "Auto-save · c/Esc close",
        Style::default().fg(Color::LightBlue),
    ));
    frame.render_widget(Paragraph::new(help).wrap(Wrap { trim: true }), help_area);
}

pub(super) fn quit(frame: &mut Frame<'_>, app: &App) {
    let inner = panel(frame, 64, 9, " Exit ", Color::LightYellow);
    let lines = vec![
        Line::styled(
            format!(
                "{} monitored · {} running",
                app.config.monitored_thread_ids.len(),
                app.jobs.len()
            ),
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ),
        Line::from("b    Keep monitoring in background"),
        Line::from("x    Close and cancel pending probes"),
        Line::from("Esc  Return to monitor"),
        Line::from(""),
        Line::styled(
            "Active resumes finish before exit.",
            Style::default().fg(Color::LightBlue),
        ),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

pub(super) fn help(frame: &mut Frame<'_>) {
    let inner = panel(frame, 70, 17, " Shortcuts · any key closes ", Color::Cyan);
    let rows = [
        ("↑↓  j/k", "Move highlight"),
        ("← / →", "Monitoring / Sessions"),
        ("Enter", "Set ▸ parent for p/P"),
        ("p / P", "Partial / full probe of ▸ parent"),
        ("Tab", "Next running job"),
        ("m", "Toggle monitoring for highlighted session"),
        ("R", "Resume highlighted session with its history"),
        ("g", "Select its replacement session"),
        ("o", "Attach to highlighted session"),
        ("r", "Reload session list"),
        ("c", "Configure checks and notifications"),
        ("q", "Background or close"),
    ];
    let lines = rows
        .into_iter()
        .map(|(key, desc)| {
            Line::from(vec![
                Span::styled(
                    format!("  {key:9}"),
                    Style::default()
                        .fg(Color::LightCyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(desc),
            ])
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), inner);
}
