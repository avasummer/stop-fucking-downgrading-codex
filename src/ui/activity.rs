use std::time::{Duration, Instant};

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, Paragraph},
};

use crate::{
    app::App,
    model::{PRODUCT_SHORT_NAME, ProbeProgress, ProbeStage},
    operations::{Job, RESPONSE_TIMEOUT, ResumeRun, ResumeStep, Work},
    storage::truncate,
};

use super::{spinner_glyph, stage_color};

fn clock(duration: Duration) -> String {
    format!("{}:{:02}", duration.as_secs() / 60, duration.as_secs() % 60)
}

fn route(app: &App, source: &str, target: Option<&str>) -> String {
    let source = app.session_label(source);
    match target {
        Some(id) => format!("{source} → {}", app.session_label(id)),
        None => source,
    }
}

fn resume_detail(run: &ResumeRun) -> String {
    let elapsed = run.stage_started.elapsed();
    match run.step {
        ResumeStep::Waiting => format!(
            "first reply · {}s / {}s · source untouched",
            elapsed.as_secs(),
            RESPONSE_TIMEOUT.as_secs()
        ),
        ResumeStep::Connecting => "connecting to app-server".into(),
        ResumeStep::Checking => "checking prior continuations and source turn".into(),
        ResumeStep::Creating {
            active_source: false,
        } => "source idle · no stop needed".into(),
        ResumeStep::Creating {
            active_source: true,
        } => "source active · waiting to hand off".into(),
        ResumeStep::Sending { .. } => "sending the session ID continuation prompt".into(),
        ResumeStep::Rechecking => "reply confirmed · checking the original turn ID".into(),
        ResumeStep::Interrupting => "reply confirmed · stopping only the captured turn".into(),
        ResumeStep::Verifying => "checking the captured turn before moving monitoring".into(),
    }
}

fn probe_label(progress: &ProbeProgress) -> String {
    if progress.current == 0 {
        progress.stage.label().into()
    } else {
        format!(
            "{} {}/{}",
            progress.stage.label(),
            progress.current,
            progress.total
        )
    }
}

pub(super) fn job_label(job: &Job, id: &str) -> String {
    let label = match &job.work {
        Work::Resume(run) if id != job.id.source => {
            format!("↳ target {}/{}", run.step.number(), run.total())
        }
        Work::Resume(run) => format!("resuming {}/{}", run.step.number(), run.total()),
        Work::Probe { progress, .. } => probe_label(progress),
    };
    format!("{label} · {}", clock(job.started.elapsed()))
}

// Count actual milestones. A new sample never resets the whole bar, and
// compaction can occur at several points without being an extra planned step.
fn probe_ratio(progress: &ProbeProgress) -> f64 {
    let total = progress.total.max(1);
    let completed = progress.current.saturating_sub(1).min(total - 1);
    let steps = match progress.stage {
        ProbeStage::Preparing => 0,
        ProbeStage::Compacting if progress.current == 0 => 0,
        ProbeStage::Forking => 1 + completed * 3,
        ProbeStage::Requesting => 2 + completed * 3,
        ProbeStage::Compacting | ProbeStage::Sampling => 3 + completed * 3,
        ProbeStage::Verifying => 1 + total * 3,
    };
    steps as f64 / (2 + total * 3) as f64
}

pub(super) fn draw_monitor(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let selected = app.selected_id();
    let job = app.jobs.foreground(selected);
    let count = app.jobs.len();
    let monitored = app.config.monitored_thread_ids.len();
    let title = format!(
        " {PRODUCT_SHORT_NAME} Monitor · {count} running · {monitored} monitored{}{} ",
        if count > 1 { " · Tab switch" } else { "" },
        if app.reloading { " · refreshing" } else { "" }
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Rgb(55, 70, 100)))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [top, bar, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);

    let (color, headline, ratio, detail) = if let Some(job) = job {
        let spin = spinner_glyph(app.spinner);
        let elapsed = clock(job.started.elapsed());
        match &job.work {
            Work::Resume(run) => {
                let route = route(app, &job.id.source, run.destination.as_deref());
                let stage = run.step.number();
                let total = run.total();
                let prefix = format!("{spin} resuming {stage}/{total} · {}", run.label());
                let wide = format!("{prefix} · {elapsed} · {route}");
                let compact = format!("{prefix} · {route}");
                let fits = |s: &str| Line::from(s).width() <= usize::from(inner.width);
                let (headline, detail) = if fits(&compact) {
                    (
                        if fits(&wide) { wide } else { compact },
                        format!("{} · {}", run.mode.label(), resume_detail(run)),
                    )
                } else {
                    let time = if run.step == ResumeStep::Waiting {
                        format!(
                            "{}s / {}s",
                            run.stage_started.elapsed().as_secs(),
                            RESPONSE_TIMEOUT.as_secs()
                        )
                    } else {
                        elapsed
                    };
                    (prefix, format!("{route} · {time}"))
                };
                (
                    Color::LightYellow,
                    headline,
                    (stage - 1) as f64 / total as f64,
                    detail,
                )
            }
            Work::Probe { plan, progress, .. } => {
                let text = if progress.stream_line.is_empty() {
                    progress.message.as_str()
                } else {
                    progress.stream_line.as_str()
                };
                let retry = app
                    .config
                    .retry_attempts
                    .get(&job.id.source)
                    .map(|n| format!(" · attempt {}/3", n + 1))
                    .unwrap_or_default();
                (
                    stage_color(progress.stage),
                    format!(
                        "{spin} {} · {} · {elapsed} · {}{} · {} nums · {} chars",
                        probe_label(progress),
                        app.session_label(&job.id.source),
                        plan.label,
                        retry,
                        progress.number_count,
                        progress.output_chars
                    ),
                    probe_ratio(progress),
                    format!("stream  {text}"),
                )
            }
        }
    } else {
        let next = app
            .monitor_next_probes
            .values()
            .min()
            .map(|due| {
                let remaining = due.saturating_duration_since(Instant::now());
                format!(" · next check in {}", clock(remaining))
            })
            .unwrap_or_default();
        let target = app
            .parent
            .as_ref()
            .map(|thread| format!("p/P target · {}", app.session_label(&thread.id)))
            .unwrap_or_else(|| "Enter selects the p/P target".into());
        (Color::LightBlue, format!("○ waiting{next}"), 0.0, target)
    };
    let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
    frame.render_widget(Paragraph::new(Span::styled(headline, style)), top);
    frame.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(color).bg(Color::Rgb(25, 31, 48)))
            .ratio(ratio)
            .label(format!("{}%", (ratio * 100.0).round() as u16)),
        bar,
    );
    frame.render_widget(
        Paragraph::new(Span::styled(detail, Style::default().fg(Color::Gray))),
        bottom,
    );
}

pub(super) fn session_activity(app: &App, id: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let bold = |color| Style::default().fg(color).add_modifier(Modifier::BOLD);
    if let Some(job) = app.jobs.for_thread(id)
        && let Some(run) = job.resume()
    {
        lines.push(Line::styled(
            format!(
                "{} · {}",
                run.mode.label(),
                route(app, &job.id.source, run.destination.as_deref())
            ),
            bold(Color::LightYellow),
        ));
        lines.push(Line::styled(
            format!(
                "Step {}/{} · {} · {}",
                run.step.number(),
                run.total(),
                run.label(),
                clock(job.started.elapsed())
            ),
            Style::default().fg(Color::White),
        ));
        lines.push(Line::styled(
            resume_detail(run),
            Style::default().fg(Color::Cyan),
        ));
        if !run.transfer_monitor {
            lines.push(Line::styled(
                "Monitoring removed · transfer disabled",
                bold(Color::Yellow),
            ));
        }
    } else if let Some(report) = app.resumes.get(id) {
        let (label, color) = if report.failed {
            ("Resume failed", Color::LightRed)
        } else {
            ("Resumed", Color::Green)
        };
        lines.push(Line::styled(
            format!(
                "{label} · {} · {} · {}",
                route(app, &report.source, report.destination.as_deref()),
                report.mode.label(),
                clock(report.elapsed)
            ),
            bold(color),
        ));
        lines.push(Line::styled(
            report.summary.clone(),
            Style::default().fg(if report.failed { color } else { Color::Gray }),
        ));
    }
    if let Some(target) = app.config.pending_continuations.get(id)
        && app.jobs.for_thread(id).is_none()
    {
        lines.push(Line::styled(
            format!("Unconfirmed · g inspect {}", app.session_label(target)),
            bold(Color::Yellow),
        ));
    } else if let Some(target) = app.config.resume_targets.get(id) {
        lines.push(Line::styled(
            format!(
                "g select replacement {} · o attach",
                app.session_label(target)
            ),
            Style::default().fg(Color::Cyan),
        ));
    }
    if let Some(error) = app.probe_errors.get(id) {
        lines.push(Line::styled(
            format!("Probe failed · {}", truncate(error, 200)),
            bold(Color::LightRed),
        ));
    }
    if let Some(due) = app.monitor_next_probes.get(id)
        && app.jobs.for_thread(id).is_none()
    {
        lines.push(Line::styled(
            format!(
                "Next check · {}",
                clock(due.saturating_duration_since(Instant::now()))
            ),
            Style::default().fg(Color::LightBlue),
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn advancing_from_one_sample_to_the_next_is_monotonic() {
        let mut progress = ProbeProgress {
            total: 3,
            ..Default::default()
        };
        let mut last = probe_ratio(&progress);
        assert_eq!(last, 0.0);
        for current in 1..=3 {
            progress.current = current;
            for stage in [
                ProbeStage::Forking,
                ProbeStage::Requesting,
                ProbeStage::Sampling,
            ] {
                progress.stage = stage;
                let ratio = probe_ratio(&progress);
                assert!(ratio > last && ratio < 1.0);
                last = ratio;
            }
        }
        progress.stage = ProbeStage::Verifying;
        assert!(probe_ratio(&progress) > last);
    }
}
