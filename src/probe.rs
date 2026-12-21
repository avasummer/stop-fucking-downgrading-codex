use anyhow::{Context, Result, anyhow};
use lmfpd::{Detector, LoadOptions, Output, generate_challenges};
use serde_json::{Value, json};
use std::{
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::mpsc::Sender,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};

use crate::{
    model::{ProbePlan, ProbeProgress, ProbeRecord, ProbeStage, ThreadInfo, UiEvent},
    rpc::{initialize, is_compaction_event, rpc, rpc_observed, ws_connect},
    snapshot::SnapshotServer,
    storage::{current_timestamp_ms, short_id, timestamp_text, truncate},
};

pub(crate) fn run_probe(
    _socket_path: &PathBuf,
    parent: &ThreadInfo,
    plan: ProbePlan,
    tx: &Sender<UiEvent>,
) -> Result<ProbeRecord> {
    let started = Instant::now();
    let parent_thread_id = parent.id.as_str();
    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Preparing,
        0,
        plan.samples,
        0,
        0,
        "",
        "copying session context and tools",
    );
    let snapshot = SnapshotServer::start(parent)?;
    let mut socket = ws_connect(&snapshot.socket_path)?;
    initialize(&mut socket)?;

    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Preparing,
        0,
        plan.samples,
        0,
        0,
        "",
        "restoring paginated context",
    );
    rpc_observed(
        &mut socket,
        2,
        "thread/resume",
        json!({
            "threadId": parent.id,
            "path": snapshot.rollout_path,
            "excludeTurns": true
        }),
        |value| {
            if is_compaction_event(value) {
                send_progress(
                    tx,
                    parent_thread_id,
                    ProbeStage::Compacting,
                    0,
                    plan.samples,
                    0,
                    0,
                    "",
                    "context compacting",
                );
            }
        },
    )?;

    let challenges = generate_challenges(plan.samples)?;
    let mut fork_thread_ids = Vec::with_capacity(challenges.len());
    let mut probe_turn_ids = Vec::with_capacity(challenges.len());
    let mut outputs = Vec::with_capacity(challenges.len());
    let mut canaries = Vec::with_capacity(challenges.len());
    for (index, challenge) in challenges.iter().enumerate() {
        let current = index + 1;
        send_progress(
            tx,
            parent_thread_id,
            ProbeStage::Forking,
            current,
            challenges.len(),
            0,
            0,
            "",
            &format!("creating prediction fork {current}/{}", challenges.len()),
        );
        let fork = rpc(
            &mut socket,
            3 + (index as u64 * 2),
            "thread/fork",
            json!({
                "threadId": parent.id,
                "experimentalPredictionMode": true,
                "ephemeral": true,
                "excludeTurns": true
            }),
        )
        .map_err(|error| {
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
        fork_thread_ids.push(fork_thread_id.clone());
        canaries.push(challenge.prompt.clone());

        send_progress(
            tx,
            parent_thread_id,
            ProbeStage::Requesting,
            current,
            challenges.len(),
            0,
            0,
            "",
            &format!("requesting canary {current}/{}", challenges.len()),
        );
        let turn = rpc(
            &mut socket,
            4 + (index as u64 * 2),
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
        probe_turn_ids.push(turn_id);
        let output =
            collect_turn_output(&mut socket, tx, parent_thread_id, current, challenges.len())?;
        if output.is_empty() {
            return Err(anyhow!("probe completed without an agent message"));
        }
        outputs.push(output);
    }

    let detector = Detector::load(&LoadOptions::default()).context("load lmfpd reference bank")?;
    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Verifying,
        challenges.len(),
        challenges.len(),
        outputs.iter().map(|output| count_numbers(output)).sum(),
        outputs.iter().map(String::len).sum(),
        outputs
            .last()
            .and_then(|output| output.lines().last())
            .unwrap_or(""),
        "scoring confidence and ranking",
    );
    let analysis_outputs = outputs
        .iter()
        .zip(&challenges)
        .map(|(text, challenge)| Output {
            text: text.clone(),
            expected_count: challenge.expected_count,
        })
        .collect::<Vec<_>>();
    let analysis = Some(
        detector
            .analyze(&analysis_outputs, plan.strict)
            .map_err(|error| anyhow!("fingerprint scoring failed: {error}"))?,
    );

    let completed_at = current_timestamp_ms();
    Ok(ProbeRecord {
        parent_thread_id: parent.id.clone(),
        fork_thread_id: fork_thread_ids.first().cloned().unwrap_or_default(),
        probe_turn_id: probe_turn_ids.first().cloned().unwrap_or_default(),
        challenge_id: challenges
            .first()
            .map(|challenge| challenge.id.clone())
            .unwrap_or_default(),
        expected_count: challenges
            .first()
            .map(|challenge| challenge.expected_count)
            .unwrap_or_default(),
        fork_mode: "prediction".into(),
        request_equivalence: "verified_by_prediction_mode".into(),
        duration_ms: started.elapsed().as_millis(),
        canary: canaries.first().cloned().unwrap_or_default(),
        output: outputs.join("\n--- sample ---\n"),
        probe_mode: plan.label.into(),
        sample_count: outputs.len(),
        fork_thread_ids,
        probe_turn_ids,
        canaries,
        outputs,
        analysis,
        status: "completed".into(),
        timestamp_ms: completed_at,
        timestamp_text: timestamp_text(completed_at),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn send_progress(
    tx: &Sender<UiEvent>,
    parent_thread_id: &str,
    stage: ProbeStage,
    current: usize,
    total: usize,
    number_count: usize,
    output_chars: usize,
    stream_line: &str,
    message: &str,
) {
    let _ = tx.send(UiEvent::Progress(ProbeProgress {
        parent_thread_id: parent_thread_id.into(),
        stage,
        current,
        total,
        number_count,
        output_chars,
        stream_line: truncate(stream_line, 120),
        message: message.into(),
    }));
}

pub(crate) fn collect_turn_output(
    socket: &mut WebSocket<UnixStream>,
    tx: &Sender<UiEvent>,
    parent_thread_id: &str,
    current: usize,
    total: usize,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut output = String::new();
    let mut turn_completed = false;
    while Instant::now() < deadline {
        let message = socket.read()?;
        let Message::Text(text) = message else {
            continue;
        };
        let value: Value = serde_json::from_str(&text)?;
        let method = value
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if is_compaction_event(&value) {
            send_progress(
                tx,
                parent_thread_id,
                ProbeStage::Compacting,
                current,
                total,
                count_numbers(&output),
                output.len(),
                output.lines().last().unwrap_or(""),
                "context compacting",
            );
        }
        if method.contains("delta")
            && let Some(delta) = value
                .pointer("/params/delta")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/params/text").and_then(Value::as_str))
        {
            output.push_str(delta);
            send_progress(
                tx,
                parent_thread_id,
                ProbeStage::Sampling,
                current,
                total,
                count_numbers(&output),
                output.len(),
                output.lines().last().unwrap_or(""),
                &format!("streaming sample {current}/{total}"),
            );
        }
        if method == "item/completed" {
            let item = value
                .pointer("/params/item")
                .cloned()
                .unwrap_or(Value::Null);
            if item.get("type").and_then(Value::as_str) == Some("agentMessage")
                && let Some(text) = item.get("text").and_then(Value::as_str)
            {
                output = text.to_owned();
            }
        }
        if method == "turn/completed" {
            send_progress(
                tx,
                parent_thread_id,
                ProbeStage::Sampling,
                current,
                total,
                count_numbers(&output),
                output.len(),
                output.lines().last().unwrap_or(""),
                &format!("sample {current}/{total} completed"),
            );
            turn_completed = true;
            break;
        }
    }
    if !turn_completed {
        return Err(anyhow!("turn timed out before turn/completed"));
    }
    Ok(output)
}

pub(crate) fn count_numbers(text: &str) -> usize {
    let mut count = 0;
    let mut in_number = false;
    for character in text.chars() {
        if character.is_ascii_digit() {
            if !in_number {
                count += 1;
                in_number = true;
            }
        } else {
            in_number = false;
        }
    }
    count
}
