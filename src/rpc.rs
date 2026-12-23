use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};

use crate::model::{PRODUCT_SLUG, SessionResumeResult, ThreadInfo, ThreadListResponse};
use crate::operations::{Reporter, ResumeMode, ResumeStep};

pub(crate) fn ws_connect(socket: &PathBuf) -> Result<WebSocket<UnixStream>> {
    let stream =
        UnixStream::connect(socket).with_context(|| format!("connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let (socket, _) =
        tungstenite::client("ws://localhost/", stream).context("Codex WebSocket handshake")?;
    socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(180)))?;
    Ok(socket)
}

// An unrelated notification must not extend a request's deadline. Restore
// the previous timeout even when the observer rejects a turn.
pub(crate) fn read_events<T>(
    socket: &mut WebSocket<UnixStream>,
    timeout: Duration,
    label: &str,
    mut accept: impl FnMut(Value) -> Result<Option<T>>,
) -> Result<T> {
    let original = socket.get_ref().read_timeout()?;
    let deadline = Instant::now() + timeout;
    let result = (|| loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("{label} timed out after {}s", timeout.as_secs());
        }
        socket.get_ref().set_read_timeout(Some(remaining))?;
        let message = match socket.read() {
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                anyhow::bail!("{label} timed out after {}s", timeout.as_secs());
            }
            other => other.with_context(|| format!("reading {label}"))?,
        };
        match message {
            Message::Text(text) => {
                if let Some(value) = accept(serde_json::from_str(&text)?)? {
                    return Ok(value);
                }
            }
            Message::Close(_) => anyhow::bail!("connection closed during {label}"),
            _ => {}
        }
    })();
    socket.get_ref().set_read_timeout(original)?;
    result
}

pub(crate) fn rpc(
    socket: &mut WebSocket<UnixStream>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    rpc_observed(socket, id, method, params, |_| {})
}

pub(crate) fn rpc_observed(
    socket: &mut WebSocket<UnixStream>,
    id: u64,
    method: &str,
    params: Value,
    mut observer: impl FnMut(&Value),
) -> Result<Value> {
    socket.send(Message::Text(
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?
        .into(),
    ))?;

    let timeout = socket
        .get_ref()
        .read_timeout()?
        .unwrap_or(Duration::from_secs(180));
    let timeout = match method {
        "initialize" | "thread/read" | "thread/list" | "thread/turns/list" | "turn/interrupt" => {
            timeout.min(Duration::from_secs(15))
        }
        "turn/start" | "thread/start" => timeout.min(Duration::from_secs(45)),
        _ => timeout,
    };
    read_events(socket, timeout, method, |mut value| {
        if value.get("method").is_none() && value.get("id").and_then(Value::as_u64) == Some(id) {
            if let Some(error) = value.get("error") {
                return Err(anyhow!("RPC {method} failed: {error}"));
            }
            return Ok(Some(value["result"].take()));
        }
        observer(&value);
        Ok(None)
    })
}

pub(crate) fn matches_turn(event: &Value, thread: &str, turn: &str) -> bool {
    let params = &event["params"];
    params["threadId"] == thread
        && params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str())
            == Some(turn)
}

// The daemon can emit turn notifications before replying to turn/start.
// Retain only this thread's relevant events and bind them to the ACK's turn.
pub(crate) fn start_observed(
    socket: &mut WebSocket<UnixStream>,
    id: u64,
    params: Value,
) -> Result<(Value, Vec<Value>)> {
    let target = params["threadId"]
        .as_str()
        .context("missing destination")?
        .to_owned();
    let mut early = Vec::new();
    let mut overflow = false;
    let response = rpc_observed(socket, id, "turn/start", params, |event| {
        if event["params"]["threadId"] == target
            && matches!(
                event["method"].as_str(),
                Some(
                    "item/agentMessage/delta"
                        | "item/started"
                        | "item/completed"
                        | "error"
                        | "turn/completed"
                )
            )
        {
            if early.len() < 1024 {
                early.push(event.clone());
            } else {
                overflow = true;
            }
        }
    })?;
    anyhow::ensure!(
        !overflow,
        "too many events before turn/start acknowledgement"
    );
    let turn = &response["turn"];
    if matches!(
        turn["status"].as_str(),
        Some("failed" | "cancelled" | "interrupted" | "error")
    ) {
        anyhow::bail!("turn ended {}: {}", turn["status"], turn["error"]);
    }
    let turn_id = turn["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("missing turn ID")?;
    early.retain(|event| matches_turn(event, &target, turn_id));
    Ok((response, early))
}

pub(crate) fn is_compaction_event(value: &Value) -> bool {
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if method.contains("compact") || method.contains("compaction") {
        return true;
    }
    value
        .pointer("/params/item/type")
        .and_then(Value::as_str)
        .map(|item_type| {
            let item_type = item_type.to_ascii_lowercase();
            item_type.contains("compact") || item_type.contains("compaction")
        })
        .unwrap_or(false)
}

pub(crate) fn initialize(socket: &mut WebSocket<UnixStream>) -> Result<()> {
    rpc(
        socket,
        1,
        "initialize",
        json!({
            "clientInfo": {
                "name": PRODUCT_SLUG,
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {
                "experimentalApi": true
            }
        }),
    )?;
    Ok(())
}

pub(crate) fn load_activity(
    socket_path: &PathBuf,
    ids: &[String],
) -> Result<Vec<(String, crate::model::Activity)>> {
    use crate::model::Activity;
    let mut socket = ws_connect(socket_path)?;
    socket
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(5)))?;
    initialize(&mut socket)?;
    let list = rpc(&mut socket, 2, "thread/loaded/list", json!({}))?;
    let loaded: std::collections::HashSet<String> = serde_json::from_value(list["data"].clone())?;
    let mut states = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        let state = if loaded.contains(id) || !list["nextCursor"].is_null() {
            rpc(
                &mut socket,
                3 + i as u64,
                "thread/read",
                json!({"threadId":id,"includeTurns":false}),
            )
            .ok()
            .and_then(|v| serde_json::from_value(v["thread"]["status"].clone()).ok())
            .unwrap_or_default()
        } else {
            Activity::NotLoaded
        };
        states.push((id.clone(), state));
    }
    Ok(states)
}

pub(crate) fn load_threads(
    socket_path: &PathBuf,
    limit: usize,
    monitored: &[String],
) -> Result<Vec<ThreadInfo>> {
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
    let mut threads = response.data;
    for (index, id) in monitored.iter().enumerate() {
        let current = threads.iter().position(|t| &t.id == id);
        if current.is_some_and(|i| {
            threads[i].model.is_some()
                && (!threads[i].preview.is_empty() || threads[i].name.is_some())
        }) {
            continue;
        }
        let Ok(mut result) = rpc(
            &mut socket,
            3 + index as u64,
            "thread/read",
            json!({"threadId":id,"includeTurns":false}),
        ) else {
            continue;
        };
        let Ok(mut thread) = serde_json::from_value::<ThreadInfo>(result["thread"].take()) else {
            continue;
        };
        if &thread.id != id {
            continue;
        }
        if let Some(i) = current {
            let previous = &threads[i];
            thread.model = thread.model.or_else(|| previous.model.clone());
            thread.name = thread.name.or_else(|| previous.name.clone());
            if thread.preview.is_empty() {
                thread.preview = previous.preview.clone();
            }
            threads[i] = thread;
        } else {
            threads.push(thread);
        }
    }
    // A historical fork's preview can be the original user's very first message.
    // Recover the link only when its own first turn has SFDC's exact prompt.
    for thread in &mut threads {
        if let Some(file) = thread
            .path
            .as_ref()
            .and_then(|p| std::fs::File::open(p).ok())
        {
            thread.resumed_from = fork_continuation(BufReader::new(file.take(256 * 1024)));
        }
    }
    Ok(threads)
}

fn fork_continuation(reader: impl BufRead) -> Option<String> {
    let mut lines = reader.lines();
    let meta: Value = serde_json::from_str(&lines.next()?.ok()?).ok()?;
    let source = meta["payload"]["forked_from_id"].as_str()?;
    let prompt = session_resume_prompt(source);
    for line in lines.take(32) {
        let record: Value = serde_json::from_str(&line.ok()?).ok()?;
        if record["type"] != "response_item" || record["payload"]["role"] != "user" {
            continue;
        }
        let text = record.pointer("/payload/content/0/text")?.as_str()?;
        if !text.starts_with("<environment_context>") {
            return (text.trim() == prompt).then(|| source.to_owned());
        }
    }
    None
}

fn resume_params(context: &Value) -> Result<(Value, Value)> {
    for key in ["model", "cwd", "approval_policy", "sandbox_policy"] {
        anyhow::ensure!(!context[key].is_null(), "missing source {key}");
    }
    let policy = &context["sandbox_policy"];
    let mode = match policy["type"].as_str() {
        Some("read-only") => "readOnly",
        Some("workspace-write") => "workspaceWrite",
        Some("danger-full-access") => "dangerFullAccess",
        _ => anyhow::bail!("unsupported source sandbox policy"),
    };
    // thread/start and thread/fork take a kebab-case SandboxMode. Only turn/start
    // takes a camelCase SandboxPolicy with the detailed filesystem options.
    let mut sandbox = json!({"type":mode});
    for (key, field) in [
        ("writable_roots", "writableRoots"),
        ("network_access", "networkAccess"),
        ("exclude_slash_tmp", "excludeSlashTmp"),
        ("exclude_tmpdir_env_var", "excludeTmpdirEnvVar"),
    ] {
        if let Some(value) = policy.get(key) {
            sandbox[field] = value.clone();
        }
    }
    let mut start = json!({
        "cwd":context["cwd"], "model":context["model"],
        "approvalPolicy":context["approval_policy"], "sandbox":policy["type"],
        "ephemeral":false
    });
    if let Some(reviewer) = context.get("approvals_reviewer") {
        start["approvalsReviewer"] = reviewer.clone();
    }
    if let Some(roots) = context.get("runtime_workspace_roots") {
        start["runtimeWorkspaceRoots"] = roots.clone();
    }
    if !context["effort"].is_null() {
        start["config"] = json!({"model_reasoning_effort":context["effort"]});
    }
    Ok((
        start,
        json!({"effort":context["effort"],"sandboxPolicy":sandbox}),
    ))
}

pub(crate) fn resume_in_new_session(
    socket_path: &PathBuf,
    parent: &ThreadInfo,
    mode: ResumeMode,
    prior: &[String],
    reporter: &Reporter,
) -> Result<SessionResumeResult> {
    let mut socket = ws_connect(socket_path)?;
    initialize(&mut socket)?;
    let parent_thread_id = parent.id.as_str();
    reporter.resume(ResumeStep::Checking);
    let mut call = |id, method: &str, params| match method {
        "turn/start" => crate::continuation::start(&mut socket, id, params, reporter),
        _ => rpc(&mut socket, id, method, params),
    };
    for (index, existing) in prior.iter().enumerate() {
        let result = call(
            100 + index as u64,
            "thread/read",
            json!({"threadId":existing, "includeTurns":false}),
        );
        match result {
            Ok(response) if response["thread"]["status"]["type"] == "active" => {
                anyhow::bail!("Continuation {existing} already active · select it and press o")
            }
            Err(error)
                if !error.to_string().contains("not found")
                    && !error.to_string().contains("no rollout found") =>
            {
                return Err(error);
            }
            _ => {}
        }
    }
    let source = read_source(parent_thread_id, &mut call)?;
    let path = source["path"]
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| parent.path.clone().filter(|path| path.is_file()));
    let path = match path {
        Some(path) => path,
        None => crate::snapshot::find_latest_rollout_path(
            &crate::storage::expand_home("~/.codex".into()),
            parent_thread_id,
        )?,
    };
    let (context, pending) =
        rollout_state(BufReader::new(std::fs::File::open(path)?), parent_thread_id)?;
    // A mismatch for a previously selected model must not replace a
    // session that changed models while the probe was running.
    if mode == ResumeMode::NewSession
        && let Some(expected) = parent.model.as_deref()
    {
        anyhow::ensure!(
            context["model"] == expected,
            "source model changed since the probe · reload before resuming"
        );
    }
    let (start, turn) = resume_params(&context)?;
    handoff(
        parent_thread_id,
        &source,
        pending.as_deref(),
        (start, turn),
        mode,
        &|step| reporter.resume(step),
        &mut call,
    )
}

// The daemon can synthesize "interrupted" for an unfinished turn owned by a
// separate Desktop process. Check the durable turn boundaries before handing off.
fn rollout_state(reader: impl BufRead, parent: &str) -> Result<(Value, Option<String>)> {
    let mut context = None;
    let mut pending = None;
    for line in reader.lines() {
        let line = line?;
        if ![
            "session_meta",
            "turn_context",
            "task_started",
            "turn_aborted",
            "task_complete",
        ]
        .iter()
        .any(|kind| line.contains(kind))
        {
            continue;
        }
        let Ok(mut record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let payload = &record["payload"];
        match record["type"].as_str() {
            Some("session_meta") => anyhow::ensure!(
                payload["id"] == parent,
                "rollout does not belong to source session"
            ),
            Some("turn_context") => context = Some(record["payload"].take()),
            Some("event_msg") => match payload["type"].as_str() {
                Some("task_started") => {
                    pending = Some(
                        payload["turn_id"]
                            .as_str()
                            .context("missing source turn id")?
                            .to_owned(),
                    )
                }
                Some("task_complete" | "turn_aborted")
                    if pending.as_deref() == payload["turn_id"].as_str() =>
                {
                    pending = None
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok((
        context.context("source session has no persisted turn context")?,
        pending,
    ))
}

fn read_source(
    parent: &str,
    call: &mut impl FnMut(u64, &str, Value) -> Result<Value>,
) -> Result<Value> {
    let mut response = call(
        2,
        "thread/read",
        json!({"threadId":parent,"includeTurns":false}),
    )?;
    let source = response["thread"].take();
    anyhow::ensure!(source["id"] == parent, "invalid source session");
    Ok(source)
}

// Never hydrate all messages (including audio and tool output) just to get a
// turn ID. A few headers also cover a new turn arriving during stop verification.
fn recent_turns(
    parent: &str,
    id: u64,
    call: &mut impl FnMut(u64, &str, Value) -> Result<Value>,
) -> Result<Vec<Value>> {
    let mut page = call(
        id,
        "thread/turns/list",
        json!({
            "threadId":parent, "sortDirection":"desc", "limit":4, "itemsView":"notLoaded"
        }),
    )?;
    let Value::Array(turns) = page["data"].take() else {
        anyhow::bail!("missing source turn headers")
    };
    Ok(turns)
}

fn handoff(
    parent: &str,
    source: &Value,
    pending: Option<&str>,
    (mut params, turn): (Value, Value),
    mode: ResumeMode,
    report: &impl Fn(ResumeStep),
    call: &mut impl FnMut(u64, &str, Value) -> Result<Value>,
) -> Result<SessionResumeResult> {
    let turns = recent_turns(parent, 3, call)?;
    let active = turns
        .iter()
        .find(|t| t["status"] == "inProgress")
        .map(|t| {
            t["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("missing active turn id")
        })
        .transpose()?;
    let status = source["status"]["type"]
        .as_str()
        .context("missing source status")?;
    if status == "notLoaded" && (pending.is_some() || active.is_some()) {
        anyhow::bail!(
            "Source running outside this daemon. Stop it in Desktop and retry R, or launch Desktop with scripts/start-desktop."
        );
    }
    anyhow::ensure!(
        active.is_some() || status != "active",
        "cannot identify active source turn"
    );
    if let (Some(expected), Some(current)) = (pending, active) {
        anyhow::ensure!(
            expected == current,
            "source turn changed during resume, retry R"
        );
    }
    if let Some(provider) = source["modelProvider"].as_str() {
        params["modelProvider"] = json!(provider);
    }
    params["threadSource"] = json!("user");
    report(ResumeStep::Creating {
        active_source: active.is_some(),
    });
    let started = if mode == ResumeMode::History {
        params["threadId"] = json!(parent);
        params["excludeTurns"] = json!(true);
        params["deferGoalContinuation"] = json!(true);
        call(4, "thread/fork", params)?
    } else {
        if let Some(project) = source["projectId"].as_str() {
            params["projectId"] = json!(project);
        }
        call(4, "thread/start", params)?
    };
    let result = start_turn(parent, started, turn, report, call)?;
    if let Some(id) = active {
        let stopped = (|| -> Result<()> {
            // During a long first response the user may have finished or
            // replaced the original turn. Never interrupt a later one.
            report(ResumeStep::Rechecking);
            let before = recent_turns(parent, 6, call)?;
            if source_stopped(&before, id)? {
                return Ok(());
            }
            anyhow::ensure!(
                before
                    .iter()
                    .any(|t| t["id"] == id && t["status"] == "inProgress"),
                "captured source turn no longer visible"
            );
            report(ResumeStep::Interrupting);
            let interrupt = call(7, "turn/interrupt", json!({"threadId":parent,"turnId":id}));
            report(ResumeStep::Verifying);
            for n in 0..10 {
                let turns = recent_turns(parent, 8 + n, call)?;
                if source_stopped(&turns, id)? {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            interrupt?;
            anyhow::bail!("source turn still active")
        })();
        stopped.with_context(|| {
            format!(
                "new session {} responded, source stop unconfirmed",
                result.new_thread_id
            )
        })?;
    }
    Ok(result)
}

fn source_stopped(turns: &[Value], id: &str) -> Result<bool> {
    anyhow::ensure!(
        !turns
            .iter()
            .any(|t| t["id"] != id && t["status"] == "inProgress"),
        "source has a different active turn, left untouched"
    );
    Ok(turns.iter().any(|t| {
        t["id"] == id
            && matches!(
                t["status"].as_str(),
                Some("interrupted" | "completed" | "failed")
            )
    }))
}

fn start_turn(
    parent_thread_id: &str,
    started: Value,
    mut turn_params: Value,
    report: &impl Fn(ResumeStep),
    call: &mut impl FnMut(u64, &str, Value) -> Result<Value>,
) -> Result<SessionResumeResult> {
    let new_thread_id = started["thread"]["id"]
        .as_str()
        .context("missing new thread id")?
        .to_owned();
    anyhow::ensure!(
        !new_thread_id.is_empty() && new_thread_id != parent_thread_id,
        "invalid destination"
    );
    report(ResumeStep::Sending {
        destination: new_thread_id.clone(),
    });
    let prompt = session_resume_prompt(parent_thread_id);
    turn_params["threadId"] = json!(new_thread_id);
    turn_params["input"] = json!([{"type":"text","text":prompt}]);
    let turn = call(5, "turn/start", turn_params)
        .with_context(|| format!("session {new_thread_id} created, continuation unconfirmed"))?;
    let turn_id = turn
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("turn/start response has no turn id"))?
        .to_owned();

    anyhow::ensure!(
        matches!(
            turn["turn"]["status"].as_str(),
            Some("inProgress" | "completed")
        ),
        "new session {new_thread_id} failed to start: {}",
        turn["turn"]["status"]
    );
    Ok(SessionResumeResult {
        new_thread_id,
        turn_id,
    })
}

pub(crate) fn session_resume_prompt(parent_thread_id: &str) -> String {
    format!("[{parent_thread_id}]\n根据这个会话继续，包括subagent")
}

#[cfg(test)]
mod tests;
