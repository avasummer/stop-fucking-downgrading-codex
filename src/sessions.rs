use anyhow::Result;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
};

use crate::{
    model::{PreviewData, PreviewMessage, SessionRow, ThreadInfo},
    snapshot::find_latest_rollout_path,
    storage::{expand_home, latest_probe_for, newest_lines, truncate},
};

pub(crate) fn thread_parent_id(thread: &ThreadInfo) -> Option<&str> {
    thread
        .parent_thread_id
        .as_deref()
        .or(thread.forked_from_id.as_deref())
        .or(thread.attached_to_thread_id.as_deref())
}

pub(crate) fn build_session_rows(threads: &[ThreadInfo], hidden_ids: &[String]) -> Vec<SessionRow> {
    let hidden = hidden_ids.iter().collect::<HashSet<_>>();
    let ids = threads
        .iter()
        .enumerate()
        .filter(|(_, thread)| !hidden.contains(&thread.id))
        .map(|(index, thread)| (thread.id.as_str(), index))
        .collect::<HashMap<_, _>>();
    let mut children: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, thread) in threads.iter().enumerate() {
        if hidden.contains(&thread.id) {
            continue;
        }
        if let Some(parent) = thread_parent_id(thread)
            && ids.contains_key(parent)
        {
            children.entry(parent.to_owned()).or_default().push(index);
        }
    }
    let mut rows = Vec::with_capacity(threads.len());
    let mut visited = HashSet::new();
    for (index, thread) in threads.iter().enumerate() {
        if hidden.contains(&thread.id) {
            continue;
        }
        let parent_is_visible =
            thread_parent_id(thread).is_some_and(|parent| ids.contains_key(parent));
        if !parent_is_visible {
            append_session_rows_recursive(
                index,
                0,
                false,
                threads,
                &children,
                &mut visited,
                &mut rows,
            );
        }
    }
    for index in 0..threads.len() {
        if hidden.contains(&threads[index].id) {
            continue;
        }
        if !visited.contains(&index) {
            append_session_rows_recursive(
                index,
                0,
                false,
                threads,
                &children,
                &mut visited,
                &mut rows,
            );
        }
    }
    rows
}

pub(crate) fn append_session_rows_recursive(
    index: usize,
    depth: usize,
    is_child: bool,
    threads: &[ThreadInfo],
    children: &HashMap<String, Vec<usize>>,
    visited: &mut HashSet<usize>,
    rows: &mut Vec<SessionRow>,
) {
    if !visited.insert(index) {
        return;
    }
    rows.push(SessionRow {
        thread_index: index,
        depth,
        is_child,
    });
    if let Some(child_indexes) = children.get(&threads[index].id) {
        for &child in child_indexes {
            append_session_rows_recursive(child, depth + 1, true, threads, children, visited, rows);
        }
    }
}

pub(crate) fn message_from_rollout_record(value: &Value) -> Option<PreviewMessage> {
    let payload = value.get("payload")?;
    let message = if payload.get("type").and_then(Value::as_str) == Some("message") {
        payload
    } else if payload.get("type").and_then(Value::as_str) == Some("item_completed") {
        payload.get("item")?
    } else {
        return None;
    };
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| match message.get("type").and_then(Value::as_str) {
            Some("AgentMessage") | Some("agentMessage") => Some("assistant".into()),
            Some("UserMessage") | Some("userMessage") => Some("user".into()),
            _ => None,
        })?;
    if role != "user" && role != "assistant" {
        return None;
    }
    let text = message
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| message.get("content").map(value_text))?;
    let text = truncate(&text, 240);
    if text.is_empty()
        || (role == "user"
            && ["<environment_context>", "# AGENTS.md instructions for "]
                .iter()
                .any(|prefix| text.starts_with(prefix)))
    {
        return None;
    }
    Some(PreviewMessage { role, text })
}

pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(value_text).collect::<Vec<_>>().join(" "),
        Value::Object(object) => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                text.into()
            } else if let Some(content) = object.get("content") {
                value_text(content)
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

pub(crate) fn load_preview(thread: &ThreadInfo, history_path: &PathBuf) -> Result<PreviewData> {
    let mut messages = Vec::new();
    let rollout_path = thread.path.clone().or_else(|| {
        let codex_home = expand_home("~/.codex".into());
        find_latest_rollout_path(&codex_home, &thread.id).ok()
    });
    if let Some(path) = rollout_path
        && path.is_file()
    {
        let file = fs::File::open(path)?;
        newest_lines(file, |line| {
            if let Ok(value) = serde_json::from_slice::<Value>(line)
                && let Some(message) = message_from_rollout_record(&value)
                && !messages.last().is_some_and(|previous: &PreviewMessage| {
                    previous.role == message.role && previous.text == message.text
                })
            {
                messages.push(message);
            }
            messages.len() >= 8
        })?;
        messages.reverse();
    }
    let recent_probe = latest_probe_for(history_path, &thread.id)?;
    Ok(PreviewData {
        messages,
        recent_probe,
    })
}
