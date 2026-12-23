use anyhow::{Context, Result, anyhow};
use lmfpd::{Detector, LoadOptions, Output, generate_challenges};
use serde_json::{Value, json};
use std::{
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};
use tungstenite::WebSocket;

use crate::{
    model::{ProbePlan, ProbeProgress, ProbeRecord, ProbeStage, ThreadInfo},
    operations::{ProbeCancel, Reporter},
    rpc::{
        initialize, is_compaction_event, matches_turn, read_events, rpc, rpc_observed,
        start_observed, ws_connect,
    },
    snapshot::SnapshotServer,
    storage::{audio_fixture_path, current_timestamp_ms, short_id, timestamp_text, truncate},
};

pub(crate) fn run_probe(
    parent: &ThreadInfo,
    plan: ProbePlan,
    reporter: &Reporter,
    cancel: &ProbeCancel,
) -> Result<ProbeRecord> {
    let started = Instant::now();
    let audio = (plan.astra_audio && is_astra63_model(parent.model.as_deref()))
        .then(audio_fixture_path)
        .transpose()?;
    let total = if audio.is_some() { 1 } else { plan.samples };
    let preparing = |stage, message: &str| {
        reporter.probe(ProbeProgress {
            stage,
            total,
            message: message.into(),
            ..Default::default()
        })
    };
    preparing(ProbeStage::Preparing, "copying session context and tools");
    let snapshot = SnapshotServer::start(parent, cancel)?;
    let mut socket = ws_connect(&snapshot.socket_path)?;
    cancel.watch(socket.get_ref())?;
    initialize(&mut socket)?;
    preparing(ProbeStage::Preparing, "restoring paginated context");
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
                preparing(ProbeStage::Compacting, "context compacting");
            }
        },
    )?;

    if let Some(path) = audio {
        let sample = Sample {
            reporter,
            current: 1,
            total,
            audio: true,
            previous: &[],
        };
        let fork = sample.fork(&mut socket)?;
        let mut turn = String::new();
        let response = sample.request(
            &mut socket,
            &fork,
            &mut turn,
            json!([
                {"type":"text","text":audio_probe_prompt()},
                {"type":"localAudio","path":path}
            ]),
        );
        let (output, verdict) = audio_outcome(response)?;
        sample.progress(
            ProbeStage::Verifying,
            &output,
            &format!("native audio result · {verdict}"),
        );
        return Ok(audio_probe_record(
            parent, started, fork, turn, output, verdict,
        ));
    }

    let challenges = generate_challenges(plan.samples)?;
    let mut fork_thread_ids = Vec::with_capacity(challenges.len());
    let mut probe_turn_ids = Vec::with_capacity(challenges.len());
    let mut outputs = Vec::with_capacity(challenges.len());
    let mut canaries = Vec::with_capacity(challenges.len());
    for (index, challenge) in challenges.iter().enumerate() {
        cancel.check()?;
        let sample = Sample {
            reporter,
            current: index + 1,
            total,
            audio: false,
            previous: &outputs,
        };
        let fork = sample.fork(&mut socket)?;
        let mut turn = String::new();
        let output = sample.request(
            &mut socket,
            &fork,
            &mut turn,
            json!([
                {"type":"text","text":challenge.prompt}
            ]),
        )?;
        anyhow::ensure!(
            !output.trim().is_empty(),
            "probe completed without an agent message"
        );
        fork_thread_ids.push(fork);
        probe_turn_ids.push(turn);
        canaries.push(challenge.prompt.clone());
        outputs.push(output);
    }
    // Release the private server before any network-bound reference bank load.
    drop(socket);
    drop(snapshot);
    cancel.check()?;
    reporter.probe(ProbeProgress {
        stage: ProbeStage::Verifying,
        current: total,
        total,
        number_count: outputs.iter().map(|output| count_numbers(output)).sum(),
        output_chars: outputs.iter().map(|output| output.chars().count()).sum(),
        stream_line: stream_tail(outputs.last().map(String::as_str).unwrap_or_default()),
        message: "scoring confidence and ranking".into(),
    });
    let detector = Detector::load(&LoadOptions::default()).context("load lmfpd reference bank")?;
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

fn is_astra63_model(model: Option<&str>) -> bool {
    model
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("gpt-6.3-astra")
}

fn audio_outcome(response: Result<String>) -> Result<(String, &'static str)> {
    match response {
        Ok(output) if output.trim().is_empty() => {
            anyhow::bail!("audio probe completed without an agent message")
        }
        Ok(output) => {
            let verdict = classify_audio_response(&output);
            Ok((output, verdict))
        }
        Err(error) if is_audio_unsupported_error(&format!("{error:#}")) => {
            Ok((format!("{error:#}"), "unsupported"))
        }
        Err(error) => Err(error),
    }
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
        probe_turn_ids: (!turn_id.is_empty())
            .then_some(turn_id)
            .into_iter()
            .collect(),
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
    if is_audio_unsupported_error(text)
        || refusal_patterns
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
        "does not support audio",
        "does not support input_audio",
        "audio input not supported",
        "unsupported input_audio",
        "audio input unsupported",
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

struct Sample<'a> {
    reporter: &'a Reporter,
    current: usize,
    total: usize,
    audio: bool,
    previous: &'a [String],
}

impl Sample<'_> {
    fn progress(&self, stage: ProbeStage, output: &str, message: &str) {
        self.reporter.probe(ProbeProgress {
            stage,
            current: self.current,
            total: self.total,
            number_count: if self.audio {
                0
            } else {
                self.previous
                    .iter()
                    .map(|s| count_numbers(s))
                    .sum::<usize>()
                    + count_numbers(output)
            },
            output_chars: self
                .previous
                .iter()
                .map(|s| s.chars().count())
                .sum::<usize>()
                + output.chars().count(),
            stream_line: stream_tail(output),
            message: message.to_owned(),
        });
    }

    fn fork(&self, socket: &mut WebSocket<UnixStream>) -> Result<String> {
        let parent = &self.reporter.id.source;
        self.progress(
            ProbeStage::Forking,
            "",
            "creating ephemeral prediction fork",
        );
        let fork = rpc(
            socket,
            3 + ((self.current - 1) as u64 * 2),
            "thread/fork",
            json!({
                "threadId": parent,
                "experimentalPredictionMode": true,
                "ephemeral": true,
                "excludeTurns": true
            }),
        )
        .with_context(|| format!("strict prediction fork failed for {}", short_id(parent)))?;
        let id = fork
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && *id != parent)
            .context("invalid prediction fork thread id")?;
        anyhow::ensure!(
            fork["thread"]["ephemeral"] != false,
            "prediction fork is persistent"
        );
        Ok(id.to_owned())
    }

    fn request(
        &self,
        socket: &mut WebSocket<UnixStream>,
        fork: &str,
        turn: &mut String,
        input: Value,
    ) -> Result<String> {
        let label = if self.audio {
            "requesting native audio"
        } else {
            "requesting numeric sample"
        };
        self.progress(ProbeStage::Requesting, "", label);
        let (ack, early) = start_observed(
            socket,
            4 + ((self.current - 1) as u64 * 2),
            json!({"threadId":fork, "input":input}),
        )?;
        *turn = ack["turn"]["id"]
            .as_str()
            .context("missing probe turn id")?
            .to_owned();
        let mut stream = TurnOutput::default();
        let mut last_update = None;
        let mut consume = |event: Value| -> Result<Option<()>> {
            if !matches_turn(&event, fork, turn) {
                return Ok(None);
            }
            match stream.receive(&event)? {
                Update::Completed => return Ok(Some(())),
                Update::Compacting => {
                    self.progress(ProbeStage::Compacting, &stream.text, "context compacting")
                }
                Update::Retrying => {
                    self.progress(ProbeStage::Requesting, &stream.text, "provider retrying")
                }
                Update::Text
                    if last_update.is_none_or(|last: Instant| {
                        last.elapsed() >= Duration::from_millis(80)
                    }) =>
                {
                    self.progress(
                        ProbeStage::Sampling,
                        &stream.text,
                        "receiving assistant output",
                    );
                    last_update = Some(Instant::now());
                }
                _ => {}
            }
            Ok(None)
        };
        let mut done = false;
        for event in early {
            if consume(event)?.is_some() {
                done = true;
                break;
            }
        }
        if !done && ack["turn"]["status"] != "completed" {
            read_events(socket, Duration::from_secs(180), "probe turn", consume)?;
        } else if let Some(items) = ack["turn"]["items"].as_array() {
            for item in items {
                stream.complete_item(item);
            }
        }
        self.progress(ProbeStage::Sampling, &stream.text, "sample received");
        Ok(stream.text)
    }
}

fn stream_tail(output: &str) -> String {
    let last = output.lines().next_back().unwrap_or_default();
    let start = last.char_indices().rev().nth(119).map_or(0, |(i, _)| i);
    truncate(&last[start..], 120)
}

#[derive(Debug, PartialEq, Eq)]
enum Update {
    Ignore,
    Text,
    Completed,
    Compacting,
    Retrying,
}

#[derive(Default)]
struct TurnOutput {
    text: String,
}

impl TurnOutput {
    fn complete_item(&mut self, item: &Value) {
        if item["type"] == "agentMessage"
            && let Some(text) = item["text"].as_str()
        {
            self.text = text.to_owned();
        }
    }

    fn receive(&mut self, value: &Value) -> Result<Update> {
        let method = value["method"].as_str().unwrap_or_default();
        if let Some(error) = protocol_event_error(value, method) {
            if value["params"]["willRetry"] == true && !is_audio_unsupported_error(&error) {
                return Ok(Update::Retrying);
            }
            anyhow::bail!("turn failed: {error}");
        }
        if is_compaction_event(value) {
            return Ok(Update::Compacting);
        }
        let params = &value["params"];
        match method {
            "item/agentMessage/delta" => {
                if let Some(text) = params["delta"].as_str() {
                    self.text.push_str(text);
                }
                Ok(Update::Text)
            }
            "item/completed" if params["item"]["type"] == "agentMessage" => {
                self.complete_item(&params["item"]);
                Ok(Update::Text)
            }
            "turn/completed" => {
                anyhow::ensure!(
                    params["turn"]["status"] == "completed",
                    "probe ended with status {}",
                    params["turn"]["status"]
                );
                if let Some(items) = params["turn"]["items"].as_array() {
                    for item in items {
                        self.complete_item(item);
                    }
                }
                Ok(Update::Completed)
            }
            _ => Ok(Update::Ignore),
        }
    }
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
            && matches!(
                turn_status.as_str(),
                "failed" | "error" | "cancelled" | "interrupted"
            ));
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
    fn unsupported_audio_is_a_verdict_not_a_retry() {
        for response in [
            Ok("我听不到音频".to_owned()),
            Err(anyhow::anyhow!(
                "Audio input is not supported by this model"
            )),
        ] {
            assert_eq!(super::audio_outcome(response).unwrap().1, "unsupported");
        }
        assert!(super::audio_outcome(Err(anyhow::anyhow!("socket timeout"))).is_err());
        assert!(super::audio_outcome(Ok(String::new())).is_err());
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

#[cfg(test)]
mod stream_tests {
    use super::*;
    use crate::operations::{Jobs, Work};
    use std::sync::mpsc;
    use tungstenite::{Message, protocol::Role};

    #[test]
    fn early_and_interleaved_events_only_use_this_forks_assistant() {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut client = WebSocket::from_raw_socket(a, Role::Client, None);
        let mut server = WebSocket::from_raw_socket(b, Role::Server, None);
        let delta = |thread: &str, turn: &str, method: &str, value: &str| json!({"method":method,"params":{"threadId":thread,"turnId":turn,"delta":value}});
        let end = |id: &str| json!({"method":"turn/completed","params":{"threadId":"fork","turn":{"id":id,"status":"completed"}}});
        let events = [
            delta("fork", "old", "item/agentMessage/delta", "444"),
            delta("fork", "new", "item/agentMessage/delta", "10, "),
            json!({"method":"error","params":{"threadId":"foreign","turnId":"new","error":"ignore"}}),
            json!({"id":4,"method":"server/request","params":{}}),
            json!({"id":4,"result":{"turn":{"status":"inProgress","id":"new"}}}),
            delta("fork", "new", "item/reasoning/textDelta", "555"),
            delta("fork", "new", "item/commandExecution/outputDelta", "666"),
            delta("fork", "old", "item/agentMessage/delta", "777"),
            delta("other", "new", "item/agentMessage/delta", "888"),
            end("previous"),
            json!({"method":"error","params":{"threadId":"fork","turnId":"new","willRetry":true,"error":{"message":"temporarily busy"}}}),
            delta("fork", "new", "item/agentMessage/delta", "23"),
            end("new"),
        ];
        for event in events {
            server
                .send(Message::Text(event.to_string().into()))
                .unwrap();
        }
        let (tx, rx) = mpsc::channel();
        let mut jobs = Jobs::default();
        let id = jobs
            .begin(
                ThreadInfo {
                    id: "source".into(),
                    ..Default::default()
                },
                Work::probe(ProbePlan::partial(1), Default::default()),
            )
            .unwrap();
        let reporter = Reporter { id, tx };
        let sample = Sample {
            reporter: &reporter,
            current: 1,
            total: 1,
            audio: false,
            previous: &[],
        };
        let mut turn = String::new();
        let text = sample
            .request(&mut client, "fork", &mut turn, json!([]))
            .unwrap();
        assert_eq!(text, "10, 23");
        assert_eq!(turn, "new");
        let Some(crate::model::UiEvent::Progress(_, last)) = rx.try_iter().last() else {
            panic!()
        };
        assert_eq!(last.output_chars, 6);
        assert_eq!(last.number_count, 2);
        assert_eq!(
            client.get_ref().read_timeout().unwrap(),
            Some(Duration::from_secs(2))
        );
    }

    #[test]
    fn interrupted_turn_never_scores_partial_text_and_audio_400_is_terminal() {
        let mut stream = TurnOutput { text: "123".into() };
        assert!(
            stream
                .receive(&json!({"method":"turn/completed","params":{
            "turn":{"status":"interrupted"}}}))
                .is_err()
        );
        let event = json!({"method":"error","params":{
            "willRetry":true,"error":{"message":"Audio input is not supported by this model"}}});
        let error = stream.receive(&event).unwrap_err();
        assert_eq!(audio_outcome(Err(error)).unwrap().1, "unsupported");
    }

    #[test]
    fn final_message_replaces_deltas_and_stream_tail_respects_character_boundaries() {
        let mut stream = TurnOutput { text: "123".into() };
        stream
            .receive(&json!({"method":"item/completed","params":{
            "item":{"type":"agentMessage","text":"完整回答"}}}))
            .unwrap();
        assert_eq!(stream.text, "完整回答");
        let text = "声".repeat(130) + "。";
        let tail = stream_tail(&text);
        assert_eq!(tail.chars().count(), 120);
        assert!(tail.ends_with('。'));
    }
}
