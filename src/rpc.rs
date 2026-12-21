use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    time::Duration,
};
use tungstenite::{Message, WebSocket, protocol::Role};

use crate::model::{PRODUCT_SLUG, SessionResumeResult, ThreadInfo, ThreadListResponse};

pub(crate) fn ws_connect(socket: &PathBuf) -> Result<WebSocket<UnixStream>> {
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

    loop {
        let message = socket.read()?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)?;
        observer(&value);
        if value.get("id").and_then(Value::as_u64) == Some(id) {
            if let Some(error) = value.get("error") {
                return Err(anyhow!("RPC {method} failed: {error}"));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }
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

pub(crate) fn load_threads(socket_path: &PathBuf, limit: usize) -> Result<Vec<ThreadInfo>> {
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

pub(crate) fn resume_in_new_session(
    socket_path: &PathBuf,
    parent_thread_id: &str,
    model: Option<&str>,
) -> Result<SessionResumeResult> {
    let mut socket = ws_connect(socket_path)?;
    initialize(&mut socket)?;

    let mut start_params = json!({});
    if let Some(model) = model.filter(|model| !model.trim().is_empty()) {
        start_params["model"] = json!(model);
    }
    let started = rpc(&mut socket, 2, "thread/start", start_params)?;
    let new_thread_id = started
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("thread/start response has no thread id"))?
        .to_owned();

    let prompt = session_resume_prompt(parent_thread_id);
    let turn = rpc(
        &mut socket,
        3,
        "turn/start",
        json!({
            "threadId": new_thread_id,
            "input": [{"type": "text", "text": prompt}]
        }),
    )?;
    let turn_id = turn
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("turn/start response has no turn id"))?
        .to_owned();

    Ok(SessionResumeResult {
        new_thread_id,
        turn_id,
    })
}

fn session_resume_prompt(parent_thread_id: &str) -> String {
    format!("[{parent_thread_id}]\n根据这个会话继续，包括subagent")
}

#[cfg(test)]
mod tests {
    use super::session_resume_prompt;

    #[test]
    fn session_resume_prompt_keeps_the_source_id_and_instruction() {
        assert_eq!(
            session_resume_prompt("01a2985e-example"),
            "[01a2985e-example]\n根据这个会话继续，包括subagent"
        );
    }
}
