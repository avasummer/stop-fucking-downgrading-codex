use anyhow::{Context, Result, anyhow};
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use lmfpd::{Analysis, Detector, LoadOptions, Output, generate_challenges};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tungstenite::{Message, WebSocket, protocol::Role};

#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Args {
    #[arg(
        long,
        default_value = "~/.codex/app-server-control/app-server-control.sock"
    )]
    socket: String,
    #[arg(long, default_value_t = 20)]
    session_limit: usize,
    #[arg(long, help = "Add and preselect an explicit parent thread ID")]
    thread: Option<String>,
    #[arg(
        long,
        default_value_t = 900,
        help = "Automatic probe interval in seconds"
    )]
    interval_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
struct ThreadInfo {
    id: String,
    #[serde(default)]
    preview: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct ThreadListResponse {
    data: Vec<ThreadInfo>,
}

#[derive(Debug, Clone, Serialize)]
struct ProbeRecord {
    parent_thread_id: String,
    fork_thread_id: String,
    probe_turn_id: String,
    challenge_id: String,
    expected_count: u64,
    fork_mode: String,
    request_equivalence: String,
    duration_ms: u128,
    canary: String,
    output: String,
    analysis: Option<Analysis>,
    status: String,
}

#[derive(Debug)]
enum UiEvent {
    Threads(Result<Vec<ThreadInfo>, String>),
    Probe(Result<ProbeRecord, String>),
}

struct App {
    socket: PathBuf,
    session_limit: usize,
    explicit_thread: Option<String>,
    interval: Duration,
    history_path: PathBuf,
    threads: Vec<ThreadInfo>,
    selected: usize,
    parent: Option<ThreadInfo>,
    last_probe: Option<ProbeRecord>,
    status: String,
    busy: bool,
    auto_probe: bool,
    next_probe: Option<Instant>,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
}

impl App {
    fn new(args: Args) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            socket: expand_home(args.socket),
            session_limit: args.session_limit,
            explicit_thread: args.thread,
            interval: Duration::from_secs(args.interval_secs.max(1)),
            history_path: expand_home("~/.codex/codex-fingerprint/probes.jsonl".into()),
            threads: Vec::new(),
            selected: 0,
            parent: None,
            last_probe: None,
            status: "Connecting to Codex app-server".into(),
            busy: false,
            auto_probe: false,
            next_probe: None,
            tx,
            rx,
        }
    }

    fn start_reload(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = "Loading Codex sessions".into();
        let socket = self.socket.clone();
        let limit = self.session_limit;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = load_threads(&socket, limit).map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Threads(result));
        });
    }

    fn start_probe(&mut self) {
        let Some(parent) = self.parent.clone() else {
            self.status = "Select a parent session first".into();
            return;
        };
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = format!("Forking {}", short_id(&parent.id));
        let socket = self.socket.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = run_probe(&socket, &parent).map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::Probe(result));
        });
    }

    fn toggle_auto_probe(&mut self) {
        if self.parent.is_none() {
            self.status = "Select a parent session first".into();
            return;
        }
        self.auto_probe = !self.auto_probe;
        self.next_probe = self.auto_probe.then(Instant::now);
        self.status = if self.auto_probe {
            format!(
                "Automatic probes enabled every {} seconds",
                self.interval.as_secs()
            )
        } else {
            "Automatic probes disabled".into()
        };
    }

    fn maybe_start_auto_probe(&mut self) {
        if self.auto_probe
            && !self.busy
            && self.parent.is_some()
            && self
                .next_probe
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.next_probe = Some(Instant::now() + self.interval);
            self.start_probe();
        }
    }

    fn poll_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                UiEvent::Threads(result) => {
                    self.busy = false;
                    match result {
                        Ok(threads) => {
                            self.threads = threads;
                            if let Some(thread_id) = &self.explicit_thread {
                                let explicit_index = if let Some(index) =
                                    self.threads.iter().position(|item| &item.id == thread_id)
                                {
                                    self.selected = index;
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
                                        },
                                    );
                                    self.selected = 0;
                                    0
                                };
                                self.parent = self.threads.get(explicit_index).cloned();
                            }
                            if self.selected >= self.threads.len() {
                                self.selected = self.threads.len().saturating_sub(1);
                            }
                            self.status = format!("{} sessions loaded", self.threads.len());
                        }
                        Err(error) => self.status = error,
                    }
                }
                UiEvent::Probe(result) => {
                    self.busy = false;
                    match result {
                        Ok(record) => {
                            self.status = format!("Probe completed: {}", record.status);
                            let _ = persist_probe(&self.history_path, &record);
                            self.last_probe = Some(record);
                        }
                        Err(error) => self.status = error,
                    }
                }
            }
        }
    }

    fn selected_thread(&self) -> Option<&ThreadInfo> {
        self.threads.get(self.selected)
    }

    fn select_parent(&mut self) {
        if let Some(thread) = self.selected_thread().cloned() {
            self.parent = Some(thread.clone());
            self.status = format!("Parent selected: {}", short_id(&thread.id));
        }
    }
}

fn main() -> Result<()> {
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
    result
}

fn run_tui(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> Result<()> {
    loop {
        app.poll_events();
        app.maybe_start_auto_probe();
        terminal.draw(|frame| draw(frame, app))?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Down | KeyCode::Char('j') => {
                        if !app.threads.is_empty() {
                            app.selected = (app.selected + 1).min(app.threads.len() - 1);
                        }
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        app.selected = app.selected.saturating_sub(1);
                    }
                    KeyCode::Enter => app.select_parent(),
                    KeyCode::Char('r') => app.start_reload(),
                    KeyCode::Char('p') => app.start_probe(),
                    KeyCode::Char('a') => app.toggle_auto_probe(),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

fn draw(frame: &mut ratatui::Frame<'_>, app: &App) {
    let areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(8),
        ])
        .split(frame.area());

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            "Codex Fingerprint TUI",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            if app.busy { "BUSY" } else { "IDLE" },
            Style::default().fg(if app.busy {
                Color::Yellow
            } else {
                Color::Green
            }),
        ),
        Span::raw("  "),
        Span::raw(&app.status),
    ]))
    .block(Block::default().borders(Borders::ALL).title("Monitor"));
    frame.render_widget(header, areas[0]);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(areas[1]);

    let items = app
        .threads
        .iter()
        .map(|thread| {
            let title = thread
                .name
                .as_deref()
                .or_else(|| (!thread.preview.is_empty()).then_some(thread.preview.as_str()))
                .unwrap_or("untitled");
            ListItem::new(vec![
                Line::from(Span::styled(title, Style::default().fg(Color::White))),
                Line::from(Span::styled(
                    format!(
                        "{}  {}",
                        short_id(&thread.id),
                        thread.model.as_deref().unwrap_or("unknown")
                    ),
                    Style::default().fg(Color::DarkGray),
                )),
            ])
        })
        .collect::<Vec<_>>();

    let mut state = ListState::default();
    if !app.threads.is_empty() {
        state.select(Some(app.selected));
    }
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Codex sessions"),
        )
        .highlight_style(Style::default().bg(Color::Blue).fg(Color::White))
        .highlight_symbol("▸ ");
    frame.render_stateful_widget(list, body[0], &mut state);

    let parent = app
        .parent
        .as_ref()
        .map(|thread| {
            let title = thread
                .name
                .as_deref()
                .or_else(|| (!thread.preview.is_empty()).then_some(thread.preview.as_str()))
                .unwrap_or("untitled");
            format!(
                "{}\n{}\n{}",
                title,
                thread.id,
                thread.model.as_deref().unwrap_or("unknown")
            )
        })
        .unwrap_or_else(|| "No parent selected\n\nPress Enter on a session".into());

    let probe = app
        .last_probe
        .as_ref()
        .map(format_probe)
        .unwrap_or_else(|| "No probe yet\n\nPress p to run a fingerprint probe".into());

    let details = Paragraph::new(format!("Parent\n{}\n\nLast probe\n{}", parent, probe))
        .block(Block::default().borders(Borders::ALL).title("Probe"))
        .wrap(Wrap { trim: true });
    frame.render_widget(details, body[1]);

    let footer = Paragraph::new(format!(
        "j/k move  Enter select  p probe  a auto ({})  r reload  q quit",
        if app.auto_probe { "on" } else { "off" }
    ))
    .block(Block::default().borders(Borders::ALL).title("Keys"));
    frame.render_widget(footer, areas[2]);
}

fn format_probe(record: &ProbeRecord) -> String {
    let prediction = record
        .analysis
        .as_ref()
        .map(|a| a.prediction_name.clone())
        .unwrap_or_else(|| "unscored".into());
    let probability = record
        .analysis
        .as_ref()
        .and_then(|a| a.probability)
        .map(|value| format!("{value:.3}"))
        .unwrap_or_else(|| "n/a".into());

    format!(
        "status: {}\nmodel: {}\nprobability: {}\nduration: {} ms\noutput: {}",
        record.status,
        prediction,
        probability,
        record.duration_ms,
        record.output.lines().next().unwrap_or("")
    )
}

fn expand_home(value: String) -> PathBuf {
    if let Some(rest) = value.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(value)
}

fn short_id(value: &str) -> String {
    value.chars().take(8).collect()
}

fn persist_probe(path: &PathBuf, record: &ProbeRecord) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, record)?;
    file.write_all(b"\n")?;
    Ok(())
}

fn ws_connect(socket: &PathBuf) -> Result<WebSocket<UnixStream>> {
    let stream =
        UnixStream::connect(socket).with_context(|| format!("connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(180)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let request = concat!(
        "GET / HTTP/1.1\r\n",
        "Host: localhost\r\n",
        "Upgrade: websocket\r\n",
        "Connection: Upgrade\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        "Sec-WebSocket-Version: 13\r\n\r\n"
    );
    (&stream).write_all(request.as_bytes())?;
    let mut response = Vec::new();
    let mut byte = [0u8; 1];
    while !response.ends_with(b"\r\n\r\n") {
        (&stream).read_exact(&mut byte)?;
        response.push(byte[0]);
        if response.len() > 16 * 1024 {
            return Err(anyhow!("Codex WebSocket handshake response is too large"));
        }
    }
    let response_text = String::from_utf8_lossy(&response);
    if !response_text.starts_with("HTTP/1.1 101") {
        return Err(anyhow!("Codex WebSocket handshake failed: {response_text}"));
    }
    Ok(WebSocket::from_raw_socket(stream, Role::Client, None))
}

fn rpc(socket: &mut WebSocket<UnixStream>, id: u64, method: &str, params: Value) -> Result<Value> {
    socket.send(Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?
        .into(),
    ))?;

    loop {
        let message = socket.read()?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)?;
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            if let Some(error) = value.get("error") {
                return Err(anyhow!("RPC {method} failed: {error}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

fn initialize(socket: &mut WebSocket<UnixStream>) -> Result<()> {
    rpc(
        socket,
        1,
        "initialize",
        json!({
            "clientInfo": {
                "name": "codex-fingerprint-tui",
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {
                "experimentalApi": true
            }
        }),
    )?;
    Ok(())
}

fn load_threads(socket_path: &PathBuf, limit: usize) -> Result<Vec<ThreadInfo>> {
    let mut socket = ws_connect(socket_path)?;
    initialize(&mut socket)?;
    let result = rpc(
        &mut socket,
        2,
        "thread/list",
        json!({
            "limit": limit,
            "sortKey": "recency_at",
            "sortDirection": "desc",
            "archived": false,
            "useStateDbOnly": true
        }),
    )?;
    let response: ThreadListResponse = serde_json::from_value(result)?;
    Ok(response.data)
}

fn run_probe(_socket_path: &PathBuf, parent: &ThreadInfo) -> Result<ProbeRecord> {
    let started = Instant::now();
    let snapshot = SnapshotServer::start(parent)?;
    let mut socket = ws_connect(&snapshot.socket_path)?;
    initialize(&mut socket)?;

    rpc(
        &mut socket,
        2,
        "thread/resume",
        json!({
            "threadId": parent.id,
            "path": snapshot.rollout_path,
            "excludeTurns": true
        }),
    )?;

    let fork_params = json!({
        "threadId": parent.id,
        "experimentalPredictionMode": true,
        "ephemeral": true,
        "excludeTurns": true
    });
    let fork = rpc(&mut socket, 3, "thread/fork", fork_params).map_err(|error| {
        anyhow!(
            "strict prediction fork failed for {}: {error:#}",
            short_id(&parent.id)
        )
    })?;
    let fork_thread_id = fork
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("fork response has no thread id"))?
        .to_string();

    let challenge = generate_challenges(1)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("lmfpd returned no challenge"))?;

    let turn = rpc(
        &mut socket,
        4,
        "turn/start",
        json!({
            "threadId": fork_thread_id,
            "input": [{"type": "text", "text": challenge.prompt}]
        }),
    )?;
    let turn_id = turn
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("turn response has no turn id"))?
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(180);
    let mut output = String::new();
    while Instant::now() < deadline {
        let message = socket.read()?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)?;
        let method = value.get("method").and_then(Value::as_str);
        if method == Some("item/completed") {
            let item = value
                .pointer("/params/item")
                .cloned()
                .unwrap_or(Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                output = item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
        }
        if method == Some("turn/completed") {
            break;
        }
    }

    if output.is_empty() {
        return Err(anyhow!("probe completed without an agent message"));
    }

    let detector = Detector::load(&LoadOptions::default()).context("load lmfpd reference bank")?;
    let analysis = detector
        .analyze(
            &[Output {
                text: output.clone(),
                expected_count: challenge.expected_count,
            }],
            false,
        )
        .ok();

    Ok(ProbeRecord {
        parent_thread_id: parent.id.clone(),
        fork_thread_id,
        probe_turn_id: turn_id,
        challenge_id: challenge.id,
        expected_count: challenge.expected_count,
        fork_mode: "prediction".into(),
        request_equivalence: "verified_by_prediction_mode".into(),
        duration_ms: started.elapsed().as_millis(),
        canary: challenge.prompt,
        output,
        analysis,
        status: "completed".into(),
    })
}

struct SnapshotServer {
    root: PathBuf,
    socket_path: PathBuf,
    rollout_path: PathBuf,
    child: Child,
}

impl SnapshotServer {
    fn start(parent: &ThreadInfo) -> Result<Self> {
        let codex_home = expand_home("~/.codex".into());
        let sessions_root = codex_home.join("sessions");
        let source_rollout = parent
            .path
            .clone()
            .filter(|path| path.starts_with(&sessions_root) && path.is_file())
            .or_else(|| find_latest_rollout_path(&codex_home, &parent.id).ok())
            .ok_or_else(|| {
                anyhow!(
                    "cannot find persisted rollout for thread {}",
                    short_id(&parent.id)
                )
            })?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // macOS limits AF_UNIX socket paths to a short fixed length. The
        // default temp directory under /var/folders/... can consume most of
        // that budget before the socket name is appended.
        let root = PathBuf::from(format!("/tmp/cfp-{stamp}"));
        let relative = source_rollout
            .strip_prefix(&sessions_root)
            .context("rollout is outside Codex sessions")?;
        let rollout_path = root.join("sessions").join(relative);
        fs::create_dir_all(&root)?;
        copy_rollout_lineage(&codex_home, &root, source_rollout.clone())?;

        let config = codex_home.join("config.toml");
        if config.exists() {
            fs::copy(config, root.join("config.toml"))?;
        }
        let catalog = codex_home.join("cc-switch-model-catalog.json");
        if catalog.exists() {
            fs::copy(catalog, root.join("cc-switch-model-catalog.json"))?;
        }

        let socket_path = root.join("app-server.sock");
        let codex_bin = std::env::var_os("CODEX_APP_SERVER_BIN")
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .or_else(|| {
                let path = PathBuf::from(
                    "/Users/summer/.codex/packages/app-server-daemon/current/bin/codex",
                );
                path.exists().then_some(path)
            })
            .unwrap_or_else(|| PathBuf::from("codex"));
        let child = Command::new(codex_bin)
            .arg("app-server")
            .arg("--listen")
            .arg(format!("unix://{}", socket_path.display()))
            .env("CODEX_HOME", &root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("start snapshot Codex app-server")?;

        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if socket_path.exists() {
                return Ok(Self {
                    root,
                    socket_path,
                    rollout_path,
                    child,
                });
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err(anyhow!("snapshot app-server did not create its socket"))
    }
}

impl Drop for SnapshotServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn find_latest_rollout_path(codex_home: &PathBuf, thread_id: &str) -> Result<PathBuf> {
    let root = codex_home.join("sessions");
    let mut pending = vec![root];
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !name.contains(thread_id) || !name.ends_with(".jsonl") {
                continue;
            }
            let modified = entry.metadata()?.modified().unwrap_or(UNIX_EPOCH);
            if best.as_ref().is_none_or(|(current, _)| modified > *current) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path).ok_or_else(|| {
        anyhow!(
            "cannot find persisted rollout for thread {}",
            short_id(thread_id)
        )
    })
}

fn copy_rollout_lineage(
    codex_home: &PathBuf,
    snapshot_root: &PathBuf,
    initial: PathBuf,
) -> Result<()> {
    let sessions_root = codex_home.join("sessions");
    let mut pending = vec![initial];
    let mut copied = std::collections::HashSet::new();

    while let Some(source) = pending.pop() {
        let source = fs::canonicalize(source)?;
        if !copied.insert(source.clone()) {
            continue;
        }

        let relative = source
            .strip_prefix(&sessions_root)
            .context("rollout lineage is outside Codex sessions")?;
        let destination = snapshot_root.join("sessions").join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&source, &destination)?;

        if let Some(source_thread_id) = history_base_thread_id(&source)? {
            let source_rollout = find_lineage_rollout_path(codex_home, &source_thread_id)?;
            pending.push(source_rollout);
        }
    }

    Ok(())
}

fn history_base_thread_id(path: &PathBuf) -> Result<Option<String>> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut first_line = String::new();
    reader.read_line(&mut first_line)?;
    if first_line.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(&first_line)
        .with_context(|| format!("parse rollout metadata in {}", path.display()))?;
    Ok(value
        .pointer("/payload/history_base/thread_id")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

fn find_lineage_rollout_path(codex_home: &PathBuf, thread_id: &str) -> Result<PathBuf> {
    let root = codex_home.join("sessions");
    let suffix = format!("{thread_id}.jsonl");
    let mut pending = vec![root];
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if !name.ends_with(&suffix) {
                continue;
            }
            let modified = entry.metadata()?.modified().unwrap_or(UNIX_EPOCH);
            if best.as_ref().is_none_or(|(current, _)| modified > *current) {
                best = Some((modified, path));
            }
        }
    }
    best.map(|(_, path)| path).ok_or_else(|| {
        anyhow!(
            "cannot find source rollout for paginated history thread {}",
            short_id(thread_id)
        )
    })
}
