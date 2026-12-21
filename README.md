# stop-fucking-downgrading-codex

The project uses **SFDC** as its short name.

A local TUI for checking whether a running Codex session still behaves like its expected model.

The monitor uses Codex app-server thread/fork with experimentalPredictionMode=true and ephemeral=true, keeps the fork and turn/start on one WebSocket connection, and injects a canary prompt into the fork. The full inherited tool catalog is preserved.

For sessions whose model is `gpt-6.3-astra`, the probe uses the native `localAudio` input item. The JSON request contains `{"type":"localAudio","path":"..."}`, so the path is the app-server's local-file reference for native audio ingestion. It is not sent as ordinary prompt text. The local fixture defaults to `~/Downloads/test.mp3`, and `SFDC_AUDIO_FIXTURE` can override it. The prompt forbids tools and file inspection. A concrete audio description is recorded as `heard`. Audio refusals and unsupported-input responses are recorded as mismatches and still trigger the configured notification.

The Config menu includes an Astra 6.3 audio validation switch. It is enabled by default. Disabling it makes Astra sessions use the numeric fingerprint probe.

For Codex Desktop sessions, the monitor copies the persisted rollout into a temporary isolated CODEX_HOME, starts a private app-server, resumes that snapshot, and performs the prediction fork there. This avoids the Desktop stdio app-server writer lock while keeping the probe in strict prediction mode.

Model fingerprint scoring uses the open-source lmfpd Rust SDK and its published reference bank.

## Keys

- j or down selects the next session
- k or up selects the previous session
- left/right switches between Monitoring and Sessions
- Enter selects the parent session
- p runs a partial one-sample fingerprint probe
- P runs a full three-sample fingerprint probe with calibrated ranking
- m moves the selected session into or out of the Monitoring list
- c opens persistent configuration
- r reloads sessions
- q asks whether to keep a resident background monitor or close

When mismatch action is set to resume, SFDC calls `thread/start` and then `turn/start` in a separate new session. It does not call Codex `thread/fork`. The new session receives the source session ID followed by `根据这个会话继续，包括subagent`.

Each session in Monitoring is probed automatically 900 seconds after its last successful sample by default. The interval can be changed with `--interval-secs` or from Config.
Completed probes are appended to `~/.codex/stop-fucking-downgrading-codex/probes.jsonl`. Configuration is stored in `~/.codex/stop-fucking-downgrading-codex/config.json`. Existing data under `~/.codex/codex-fingerprint/` is migrated on first startup. The TUI shows the latest session messages, probe ranking, confidence when available, sample count, number count, latest absolute and relative probe time, and live probe progress.

When the current thread is not visible near the top of the session list, pass it explicitly with `--thread THREAD_ID`.

## Build

The repository vendors the small `lmfpd` Rust SDK manifest as `vendor/lmfpd-patched`. Its fingerprint implementation is unchanged. The patch selects macOS native TLS for its HTTP data loader, which avoids the `aws-lc-sys` build dependency on this macOS arm64 toolchain.

```bash
cargo build
cargo test
```
