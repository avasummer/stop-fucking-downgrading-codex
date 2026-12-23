//! Confirm that a replacement received a model response before interrupting its source.
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::os::unix::net::UnixStream;
use tungstenite::WebSocket;

use crate::{
    operations::{RESPONSE_TIMEOUT, Reporter, ResumeStep},
    rpc::{matches_turn, read_events, start_observed},
};

fn progress(event: &Value, thread_id: &str, turn_id: &str) -> Option<Result<()>> {
    if !matches_turn(event, thread_id, turn_id) {
        return None;
    }
    let p = &event["params"];
    match event["method"].as_str()? {
        "error" if p["willRetry"] != true => Some(Err(anyhow!("turn failed: {}", p["error"]))),
        "turn/completed" => Some(match p["turn"]["status"].as_str() {
            Some("completed") => Ok(()),
            _ => Err(anyhow!(
                "turn ended {}: {}",
                p["turn"]["status"],
                p["turn"]["error"]
            )),
        }),
        "item/agentMessage/delta" if p["delta"].as_str().is_some_and(|s| !s.trim().is_empty()) => {
            Some(Ok(()))
        }
        "item/started" | "item/completed" => match p["item"]["type"].as_str()? {
            "agentMessage"
                if p["item"]["text"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()) =>
            {
                Some(Ok(()))
            }
            "commandExecution"
            | "mcpToolCall"
            | "dynamicToolCall"
            | "collabAgentToolCall"
            | "webSearch"
            | "fileChange" => Some(Ok(())),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn start(
    socket: &mut WebSocket<UnixStream>,
    id: u64,
    params: Value,
    reporter: &Reporter,
) -> Result<Value> {
    let target = params["threadId"]
        .as_str()
        .context("missing destination")?
        .to_owned();
    let (response, early) = start_observed(socket, id, params)?;
    let turn = &response["turn"];
    if turn["status"] != "inProgress" {
        return Ok(response);
    }
    let turn_id = turn["id"]
        .as_str()
        .context("missing continuation turn ID")?;
    reporter.resume(ResumeStep::Waiting);
    let mut confirmed = false;
    for event in early {
        if let Some(result) = progress(&event, &target, turn_id) {
            // A failure already buffered after a delta takes precedence.
            result?;
            confirmed = true;
        }
    }
    if !confirmed {
        read_events(socket, RESPONSE_TIMEOUT, "first reply", |event| {
            progress(&event, &target, turn_id).transpose()
        })
        .context("replacement response unconfirmed, source left running")?;
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requires_progress_from_this_replacement_turn() {
        let mut event = json!({"method":"item/completed","params":{
            "threadId":"dst","turnId":"new","item":{"type":"userMessage"}
        }});
        assert!(progress(&event, "dst", "new").is_none());
        event["params"]["item"] = json!({"type":"agentMessage","text":"working"});
        assert!(progress(&event, "src", "new").is_none());
        assert!(progress(&event, "dst", "other").is_none());
        assert!(progress(&event, "dst", "new").unwrap().is_ok());
    }

    #[test]
    fn failure_after_acknowledgment_does_not_confirm_handoff() {
        let mut event = json!({"method":"error","params":{
            "threadId":"dst","turnId":"new","willRetry":true,"error":{"message":"busy"}
        }});
        assert!(progress(&event, "dst", "new").is_none());
        event["params"]["willRetry"] = json!(false);
        assert!(progress(&event, "dst", "new").unwrap().is_err());
        let end = json!({"method":"turn/completed","params":{
            "threadId":"dst","turn":{"id":"new","status":"failed"}
        }});
        assert!(progress(&end, "dst", "new").unwrap().is_err());
    }
}
