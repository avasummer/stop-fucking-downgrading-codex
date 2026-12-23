use super::App;
use crate::{
    model::{Args, FocusPane, ProbePlan},
    storage::save_config,
    ui::{draw, handle_config_key},
};
use anyhow::Result;
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{io, thread, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitMode {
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
        if app.closing && app.jobs.len() == 0 {
            return Ok(ExitMode::Close);
        }
        if !app.closing {
            app.refresh_activity();
            app.ensure_preview();
            app.maybe_start_auto_probe();
        }
        terminal.draw(|frame| draw(frame, app))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if app.closing {
                if key.code == KeyCode::Char('b') {
                    return Ok(ExitMode::Background);
                }
                continue;
            }
            if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                app.help_open = false;
                app.config_open = false;
                app.quit_prompt = true;
                continue;
            }
            if app.help_open {
                app.help_open = false;
                if matches!(key.code, KeyCode::Char('q')) {
                    app.quit_prompt = true;
                }
                continue;
            }
            if app.config_open && handle_config_key(app, key.code) {
                continue;
            }
            if app.quit_prompt {
                match key.code {
                    KeyCode::Char('b') => return Ok(ExitMode::Background),
                    KeyCode::Char('x') => {
                        app.quit_prompt = false;
                        app.closing = true;
                        app.jobs.cancel_probes();
                    }
                    KeyCode::Esc => app.quit_prompt = false,
                    _ => {}
                }
                continue;
            }
            match key.code {
                KeyCode::Char('?') => app.help_open = true,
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
                KeyCode::Tab => app.next_job(),
                KeyCode::Char('g') => app.jump_to_replacement(),
                KeyCode::Char('r') => {
                    app.status = "Reloading sessions".into();
                    app.start_reload();
                }
                KeyCode::Char('p') => {
                    app.start_probe(ProbePlan::partial(app.config.partial_samples))
                }
                KeyCode::Char('P') => app.start_probe(ProbePlan::full()),
                KeyCode::Char('m') => app.toggle_monitoring(),
                KeyCode::Char('R') => app.start_manual_resume(),
                KeyCode::Char('o') => attach_selected(terminal, app)?,
                KeyCode::Char('c') => app.config_open = true,
                _ => {}
            }
        }
    }
}

fn attach_selected(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let Some(thread) = app.selected_thread() else {
        app.status = "Select a loaded session first".into();
        return Ok(());
    };
    if thread.ephemeral
        || app
            .jobs
            .for_thread(&thread.id)
            .is_some_and(|job| job.resume().is_some())
    {
        app.status = "Select a persistent session after resume completes".into();
        return Ok(());
    }
    let id = thread.id.clone();
    let mut client = match crate::attach::client(&app.socket, &id) {
        Ok(client) => client,
        Err(err) => {
            app.status = format!("Cannot attach · {err:#}");
            return Ok(());
        }
    };
    #[cfg(target_os = "macos")]
    match crate::attach::open_window(&client) {
        Ok(true) => {
            app.status = format!("Opening {id} in Ghostty");
            return Ok(());
        }
        Err(err) => {
            app.status = format!("Cannot open Ghostty · {err:#}");
            return Ok(());
        }
        Ok(false) => {}
    }

    // Give Codex the foreground terminal, but keep the monitor ticking.
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    let result = client.spawn().and_then(|mut child| {
        loop {
            if let Some(exit) = child.try_wait()? {
                break Ok(exit);
            }
            app.poll_events();
            app.maybe_start_auto_probe();
            thread::sleep(Duration::from_millis(200));
        }
    });
    enable_raw_mode()?;
    execute!(terminal.backend_mut(), EnterAlternateScreen)?;
    terminal.clear()?;
    app.status = match result {
        Ok(exit) if exit.success() => format!("Returned from {id}"),
        Ok(exit) => format!("Codex exited with {exit}"),
        Err(err) => format!("Cannot start Codex · {err}"),
    };
    Ok(())
}

fn drain_jobs(app: &mut App) {
    while app.jobs.len() > 0 {
        app.poll_events();
        if app.jobs.len() > 0 {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn run_background(app: &mut App, owner: &crate::resident::Owner) -> Result<()> {
    crate::resident::ready()?;
    app.start_reload();
    while !owner.foreground_requested()? {
        app.poll_events();
        app.maybe_start_auto_probe();
        thread::sleep(Duration::from_millis(200));
    }
    // Never interrupt a handoff or restart a probe simply because the user
    // is reopening the TUI.
    drain_jobs(app);
    save_config(&crate::storage::config_path(), &app.config)
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

fn foreground(app: &mut App) -> Result<ExitMode> {
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    app.start_reload();
    run_tui(&mut terminal, app)
}

pub(crate) fn run() -> Result<()> {
    let args = Args::parse();
    crate::operations::install_worker_hook();
    let resident = args.resident_worker;
    let path = crate::storage::config_path();
    let owner = crate::resident::Owner::claim(path.parent().expect("config directory"), resident)?;
    // Read the final state only after any previous owner has saved it.
    let mut app = App::new(args)?;
    if resident {
        anyhow::ensure!(app.config.resident, "resident monitoring was disabled");
        return run_background(&mut app, &owner);
    }
    if app.config.resident {
        app.config.resident = false;
        save_config(&path, &app.config)?;
    }
    let result = foreground(&mut app);
    if result.is_err() {
        app.closing = true;
        app.jobs.cancel_probes();
    }
    if app.jobs.len() > 0 {
        eprintln!(
            "Finishing {} active operations before leaving…",
            app.jobs.len()
        );
        drain_jobs(&mut app);
    }
    app.config.resident = result? == ExitMode::Background;
    save_config(&path, &app.config)?;
    if app.config.resident {
        drop(owner);
        crate::resident::launch(&app.socket, app.session_limit)?;
    }
    Ok(())
}
