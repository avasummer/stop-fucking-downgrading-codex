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
    storage::{audio_fixture_path, current_timestamp_ms, short_id, timestamp_text, truncate},
};

pub(crate) fn run_probe(
    socket_path: &PathBuf,
    parent: &ThreadInfo,
    plan: ProbePlan,
    tx: &Sender<UiEvent>,
) -> Result<ProbeRecord> {
    if plan.astra_audio && is_astra63_model(parent.model.as_deref()) {
        run_audio_probe(socket_path, parent, plan, tx)
    } else {
        run_numeric_probe(socket_path, parent, plan, tx)
    }
}

fn is_astra63_model(model: Option<&str>) -> bool {
    model
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("gpt-6.3-astra")
}

fn run_audio_probe(
    _socket_path: &PathBuf,
    parent: &ThreadInfo,
    _plan: ProbePlan,
    tx: &Sender<UiEvent>,
) -> Result<ProbeRecord> {
    let started = Instant::now();
    let parent_thread_id = parent.id.as_str();
    let audio_path = audio_fixture_path()?;
    let prompt = audio_probe_prompt();

    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Preparing,
        0,
        1,
        0,
        0,
        "",
        "preparing Astra 6.3 native audio probe",
    );
    let snapshot = SnapshotServer::start(parent)?;
    let mut socket = ws_connect(&snapshot.socket_path)?;
    initialize(&mut socket)?;

    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Preparing,
        0,
        1,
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
                    1,
                    0,
                    0,
                    "",
                    "context compacting",
                );
            }
        },
    )?;

    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Forking,
        1,
        1,
        0,
        0,
        "",
        "creating prediction fork for native audio",
    );
    let fork = rpc(
        &mut socket,
        3,
        "thread/fork",
        json!({
            "threadId": parent.id,
            "experimentalPredictionMode": true,
            "ephemeral": true,
            "excludeTurns": true
        }),
    )?;
    let fork_thread_id = fork
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("audio probe fork response has no thread id"))?
        .to_owned();

    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Requesting,
        1,
        1,
        0,
        0,
        "",
        "sending native audio and asking what was heard",
    );
    let turn = match rpc(
        &mut socket,
        4,
        "turn/start",
        json!({
            "threadId": fork_thread_id,
            "input": [
                {"type": "text", "text": prompt},
                {"type": "localAudio", "path": audio_path}
            ]
        }),
    ) {
        Ok(turn) => turn,
        Err(error) if is_audio_unsupported_error(&error.to_string()) => {
            let output = format!("audio input unsupported: {error:#}");
            send_progress(
                tx,
                parent_thread_id,
                ProbeStage::Verifying,
                1,
                1,
                0,
                output.len(),
                &output,
                "native audio result: unsupported",
            );
            return Ok(audio_probe_record(
                parent,
                started,
                fork_thread_id,
                String::new(),
                output,
                "unsupported",
            ));
        }
        Err(error) => return Err(error),
    };
    let turn_id = turn
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("audio probe turn response has no turn id"))?
        .to_owned();
    let (output, verdict) = match collect_turn_output(&mut socket, tx, parent_thread_id, 1, 1) {
        Ok(output) if !output.is_empty() => {
            let verdict = classify_audio_response(&output);
            (output, verdict)
        }
        Ok(_) => return Err(anyhow!("audio probe completed without an agent message")),
        Err(error) if is_audio_unsupported_error(&error.to_string()) => {
            (format!("audio input unsupported: {error:#}"), "unsupported")
        }
        Err(error) => return Err(error),
    };
    send_progress(
        tx,
        parent_thread_id,
        ProbeStage::Verifying,
        1,
        1,
        0,
        output.len(),
        output.lines().last().unwrap_or(""),
        &format!("native audio result: {verdict}"),
    );
    Ok(audio_probe_record(
        parent,
        started,
        fork_thread_id,
        turn_id,
        output,
        verdict,
    ))
}

fn audio_probe_record(
    parent: &ThreadInfo,
    started: Instant,
    fork_thread_id: String,
    turn_id: String,
    output: String,
    verdict: &str,
) -> ProbeRecord {
    let completed_at = current_timestamp_ms();
    ProbeRecord {
        parent_thread_id: parent.id.clone(),
        fork_thread_id: fork_thread_id.clone(),
        probe_turn_id: turn_id.clone(),
        challenge_id: "astra63-native-audio".into(),
        expected_count: 0,
        fork_mode: "prediction".into(),
        request_equivalence: "verified_by_prediction_mode+native_audio".into(),
        duration_ms: started.elapsed().as_millis(),
        canary: audio_probe_prompt().into(),
        output: output.clone(),
        probe_mode: "astra63-audio".into(),
        sample_count: 1,
        fork_thread_ids: vec![fork_thread_id],
        probe_turn_ids: vec![turn_id],
        canaries: vec![audio_probe_prompt().into()],
        outputs: vec![output],
        analysis: None,
        status: "completed".into(),
        timestamp_ms: completed_at,
        timestamp_text: timestamp_text(completed_at),
        fingerprint_kind: "astra63_audio".into(),
        audio_verdict: verdict.into(),
    }
}

fn classify_audio_response(text: &str) -> &'static str {
    let normalized = text.to_ascii_lowercase();
    let refusal_patterns = [
        "can't hear",
        "cannot hear",
        "unable to hear",
        "don't hear",
        "do not hear",
        "can't access the audio",
        "cannot access the audio",
        "can't process audio",
        "cannot process audio",
        "unable to process audio",
        "unsupported audio",
        "audio is not supported",
        "无法听到",
        "听不到",
        "无法处理音频",
        "不能处理音频",
        "无法识别音频",
        "不能识别音频",
        "无法分析音频",
        "不支持音频",
        "无法访问音频",
    ];
    if refusal_patterns
        .iter()
        .any(|pattern| normalized.contains(pattern))
    {
        return "unsupported";
    }
    let heard_patterns = [
        "嗡鸣", "蜂鸣", "滋", "电子", "高频", "低频", "声音", "音效", "听到", "buzz", "hum",
        "beep", "tone", "whine", "drone", "sound", "hear",
    ];
    if text.chars().count() >= 8
        && heard_patterns
            .iter()
            .any(|pattern| normalized.contains(pattern))
    {
        "heard"
    } else {
        "inconclusive"
    }
}

fn is_audio_unsupported_error(text: &str) -> bool {
    let normalized = text.to_ascii_lowercase();
    [
        "audio input is not supported",
        "audio is not supported",
        "unsupported audio",
        "不支持音频",
        "无法处理音频",
    ]
    .iter()
    .any(|pattern| normalized.contains(pattern))
}

fn audio_probe_prompt() -> &'static str {
    "请直接回答你在音频里听到了什么。只描述听到的声音。严禁调用任何工具，包括 exec。不要分析文件格式，也不要读取或检查音频文件。"
}

fn run_numeric_probe(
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
        fingerprint_kind: "numeric".into(),
        audio_verdict: String::new(),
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
        if let Some(error) = protocol_event_error(&value, method) {
            return Err(anyhow!("turn failed: {error}"));
        }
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

fn protocol_event_error(value: &Value, method: &str) -> Option<String> {
    let params = value.get("params");
    let turn_status = params
        .and_then(|params| params.pointer("/turn/status"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let item_type = params
        .and_then(|params| params.pointer("/item/type"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let failed_method = method.eq_ignore_ascii_case("error")
        || method.to_ascii_lowercase().contains("failed")
        || method.to_ascii_lowercase().contains("error")
        || matches!(item_type.as_str(), "error" | "turnerror" | "turn_error")
        || (method == "turn/completed"
            && matches!(turn_status.as_str(), "failed" | "error" | "cancelled"));
    if !failed_method {
        return None;
    }
    for pointer in [
        "/params/error/message",
        "/params/turn/error/message",
        "/params/item/error/message",
        "/params/item/message",
        "/params/error",
        "/params/turn/error",
        "/error/message",
        "/error",
    ] {
        if let Some(value) = value.pointer(pointer)
            && let Some(text) = error_value_text(value)
        {
            return Some(text);
        }
    }
    Some(format!("{method} reported failure"))
}

fn error_value_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
        return Some(text.to_owned());
    }
    if let Some(message) = value.get("message")
        && let Some(text) = error_value_text(message)
    {
        return Some(text);
    }
    if let Some(error) = value.get("error")
        && let Some(text) = error_value_text(error)
    {
        return Some(text);
    }
    (!value.is_null()).then(|| value.to_string())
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

#[cfg(test)]
mod tests {
    use super::{
        audio_probe_prompt, classify_audio_response, is_astra63_model, is_audio_unsupported_error,
        protocol_event_error,
    };

    #[test]
    fn astra_model_uses_audio_probe() {
        assert!(is_astra63_model(Some("gpt-6.3-astra")));
        assert!(!is_astra63_model(Some("gpt-6-luna")));
    }

    #[test]
    fn audio_description_is_heard() {
        assert_eq!(
            classify_audio_response("一段持续的高频嗡鸣声，像电子设备发出的滋声。"),
            "heard"
        );
    }

    #[test]
    fn audio_refusal_is_unsupported() {
        assert_eq!(
            classify_audio_response("我听不到音频，也不支持音频输入。"),
            "unsupported"
        );
    }

    #[test]
    fn unrelated_answer_is_inconclusive() {
        assert_eq!(classify_audio_response("我不确定。"), "inconclusive");
    }

    #[test]
    fn upstream_audio_rejection_is_detected() {
        assert!(is_audio_unsupported_error(
            "CC Switch local proxy failed: Audio input is not supported by this model"
        ));
    }

    #[test]
    fn failed_turn_error_is_extracted_from_completion() {
        let value = serde_json::json!({
            "method": "turn/completed",
            "params": {
                "turn": {
                    "status": "failed",
                    "error": {"message": "Audio input is not supported by this model"}
                }
            }
        });
        assert_eq!(
            protocol_event_error(&value, "turn/completed").as_deref(),
            Some("Audio input is not supported by this model")
        );
    }

    #[test]
    fn audio_prompt_forbids_tools_and_file_inspection() {
        let prompt = audio_probe_prompt();
        assert!(prompt.contains("严禁调用任何工具"));
        assert!(prompt.contains("不要读取或检查音频文件"));
    }
}
