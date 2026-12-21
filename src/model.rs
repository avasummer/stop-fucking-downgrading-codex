use clap::Parser;
use lmfpd::Analysis;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub(crate) const PRODUCT_NAME: &str = "Stop Fucking Downgrading Codex";
pub(crate) const PRODUCT_SHORT_NAME: &str = "SFDC";
pub(crate) const PRODUCT_SLUG: &str = "stop-fucking-downgrading-codex";

#[derive(Debug, Parser)]
#[command(author, version, about)]
pub(crate) struct Args {
    #[arg(
        long,
        default_value = "~/.codex/app-server-control/app-server-control.sock"
    )]
    pub(crate) socket: String,
    #[arg(long, default_value_t = 20)]
    pub(crate) session_limit: usize,
    #[arg(long, help = "Add and preselect an explicit parent thread ID")]
    pub(crate) thread: Option<String>,
    #[arg(long, help = "Monitoring probe interval in seconds")]
    pub(crate) interval_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ThreadInfo {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) preview: String,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) path: Option<PathBuf>,
    #[serde(default, rename = "parentThreadId")]
    pub(crate) parent_thread_id: Option<String>,
    #[serde(default, rename = "forkedFromId")]
    pub(crate) forked_from_id: Option<String>,
    #[serde(default, rename = "attachedToThreadId")]
    pub(crate) attached_to_thread_id: Option<String>,
    #[serde(default)]
    pub(crate) ephemeral: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ThreadListResponse {
    pub(crate) data: Vec<ThreadInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProbeRecord {
    pub(crate) parent_thread_id: String,
    pub(crate) fork_thread_id: String,
    pub(crate) probe_turn_id: String,
    pub(crate) challenge_id: String,
    pub(crate) expected_count: u64,
    pub(crate) fork_mode: String,
    pub(crate) request_equivalence: String,
    pub(crate) duration_ms: u128,
    pub(crate) canary: String,
    pub(crate) output: String,
    #[serde(default)]
    pub(crate) probe_mode: String,
    #[serde(default)]
    pub(crate) sample_count: usize,
    #[serde(default)]
    pub(crate) fork_thread_ids: Vec<String>,
    #[serde(default)]
    pub(crate) probe_turn_ids: Vec<String>,
    #[serde(default)]
    pub(crate) canaries: Vec<String>,
    #[serde(default)]
    pub(crate) outputs: Vec<String>,
    pub(crate) analysis: Option<Analysis>,
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) timestamp_ms: u64,
    #[serde(default)]
    pub(crate) timestamp_text: String,
    #[serde(default)]
    pub(crate) fingerprint_kind: String,
    #[serde(default)]
    pub(crate) audio_verdict: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbePlan {
    pub(crate) samples: usize,
    pub(crate) strict: bool,
    pub(crate) label: &'static str,
    pub(crate) astra_audio: bool,
}

impl ProbePlan {
    pub(crate) fn partial(samples: usize) -> Self {
        Self {
            samples: samples.clamp(1, 3),
            strict: false,
            label: "partial",
            astra_audio: true,
        }
    }

    pub(crate) fn full() -> Self {
        Self {
            samples: 3,
            strict: true,
            label: "full",
            astra_audio: true,
        }
    }

    pub(crate) fn auto(samples: usize) -> Self {
        Self {
            samples: samples.clamp(1, 3),
            strict: samples >= 3,
            label: "auto",
            astra_audio: true,
        }
    }

    pub(crate) fn with_astra_audio(self, enabled: bool) -> Self {
        Self {
            astra_audio: enabled,
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum MismatchAction {
    #[serde(rename = "notify")]
    #[default]
    Notify,
    #[serde(rename = "resume_session", alias = "fork_continue_todo")]
    ResumeSession,
}

impl MismatchAction {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Notify => "notify",
            Self::ResumeSession => "new session + resume by session ID",
        }
    }

    pub(crate) fn next(self) -> Self {
        match self {
            Self::Notify => Self::ResumeSession,
            Self::ResumeSession => Self::Notify,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AppConfig {
    #[serde(default = "default_partial_samples")]
    pub(crate) partial_samples: usize,
    #[serde(default = "default_auto_samples")]
    pub(crate) auto_samples: usize,
    #[serde(default = "default_auto_interval_secs")]
    pub(crate) auto_interval_secs: u64,
    #[serde(default)]
    pub(crate) mismatch_action: MismatchAction,
    #[serde(default = "default_astra_audio_probe")]
    pub(crate) astra_audio_probe: bool,
    #[serde(default)]
    pub(crate) resident: bool,
    #[serde(default)]
    pub(crate) monitored_thread_ids: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            partial_samples: default_partial_samples(),
            auto_samples: default_auto_samples(),
            auto_interval_secs: default_auto_interval_secs(),
            mismatch_action: MismatchAction::Notify,
            astra_audio_probe: default_astra_audio_probe(),
            resident: false,
            monitored_thread_ids: Vec::new(),
        }
    }
}

fn default_partial_samples() -> usize {
    1
}

fn default_auto_samples() -> usize {
    1
}

fn default_auto_interval_secs() -> u64 {
    900
}

fn default_astra_audio_probe() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeStage {
    Idle,
    Loading,
    Preparing,
    Compacting,
    Forking,
    Requesting,
    Sampling,
    Verifying,
    Completed,
    Failed,
}

impl ProbeStage {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Idle => "waiting",
            Self::Loading => "loading",
            Self::Preparing => "preparing",
            Self::Compacting => "compacting",
            Self::Forking => "forking",
            Self::Requesting => "requesting",
            Self::Sampling => "sampling",
            Self::Verifying => "verifying",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProbeProgress {
    pub(crate) parent_thread_id: String,
    pub(crate) stage: ProbeStage,
    pub(crate) current: usize,
    pub(crate) total: usize,
    pub(crate) number_count: usize,
    pub(crate) output_chars: usize,
    pub(crate) stream_line: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone)]
pub(crate) struct PreviewMessage {
    pub(crate) role: String,
    pub(crate) text: String,
}

#[derive(Debug)]
pub(crate) struct PreviewData {
    pub(crate) messages: Vec<PreviewMessage>,
    pub(crate) recent_probe: Option<ProbeRecord>,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionResumeResult {
    pub(crate) new_thread_id: String,
    pub(crate) turn_id: String,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionRow {
    pub(crate) thread_index: usize,
    pub(crate) depth: usize,
    pub(crate) is_child: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusPane {
    Monitoring,
    Sessions,
}

#[derive(Debug)]
pub(crate) enum UiEvent {
    Threads(Result<Vec<ThreadInfo>, String>),
    Preview {
        thread_id: String,
        result: Result<PreviewData, String>,
    },
    Progress(ProbeProgress),
    Probe {
        parent_thread_id: String,
        result: Result<ProbeRecord, String>,
    },
    Resume {
        parent_thread_id: String,
        result: Result<SessionResumeResult, String>,
    },
}

#[cfg(test)]
mod tests {
    use super::{AppConfig, MismatchAction, ProbePlan};

    #[test]
    fn old_mismatch_action_config_is_still_accepted() {
        let config: AppConfig =
            serde_json::from_str(r#"{"mismatch_action":"fork_continue_todo"}"#).unwrap();
        assert_eq!(config.mismatch_action, MismatchAction::ResumeSession);
    }

    #[test]
    fn astra_audio_validation_defaults_to_enabled_and_can_be_disabled() {
        let config: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(config.astra_audio_probe);
        assert!(!ProbePlan::partial(1).with_astra_audio(false).astra_audio);
    }
}
