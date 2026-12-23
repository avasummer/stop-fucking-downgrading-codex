# stop-fucking-downgrading-codex

The project uses **SFDC** as its short name.

A local TUI for checking whether a running Codex session still behaves like its expected model.

The monitor uses Codex app-server thread/fork with experimentalPredictionMode=true and ephemeral=true, keeps the fork and turn/start on one WebSocket connection, and injects a canary prompt into the fork. The full inherited tool catalog is preserved.

For sessions whose model is `gpt-6.3-astra`, the probe uses the native `localAudio` input item. The JSON request contains `{"type":"localAudio","path":"..."}`, so the path is the app-server's local-file reference for native audio ingestion. It is not sent as ordinary prompt text. The repository includes `assets/test.mp3` as the local fixture, and `SFDC_AUDIO_FIXTURE` can override it. The prompt forbids tools and file inspection. A concrete audio description is recorded as `heard`. Audio refusals and unsupported-input responses are recorded as mismatches and still trigger the configured notification.

The Config menu includes an Astra 6.3 audio validation switch. It is enabled by default. Disabling it makes Astra sessions use the numeric fingerprint probe.

For Codex Desktop sessions, the monitor copies the persisted rollout into a temporary isolated CODEX_HOME, starts a private app-server, resumes that snapshot, and performs the prediction fork there. This avoids the Desktop stdio app-server writer lock while keeping the probe in strict prediction mode.

Model fingerprint scoring uses the open-source lmfpd Rust SDK and its published reference bank.

## Keys

- j or down selects the next session
- k or up selects the previous session
- left/right switches between Monitoring and Sessions
- Enter marks the parent for `p` and `P` with ▸. Moving the highlight or running a scheduled check leaves this selection intact.
- p uses the configured partial sample count, one by default
- P runs three numeric samples for calibrated ranking. With Astra audio enabled, both probe keys send a single native clip.
- Tab cycles through running jobs without changing the selected parent
- g highlights the replacement of the current session, including a destination whose handoff is still unconfirmed
- ? shows shortcuts
- m moves the selected session into or out of the Monitoring list
- o attaches an interactive Codex client to the highlighted session on the same app-server socket. It opens a fresh window in Ghostty on macOS. In other terminals, exit the client to return to SFDC. Monitoring continues while attached.
- R forks the selected history into a persistent session with the source model, effort, working directory, approval and sandbox settings. R checks for a response from the continuation, interrupts only the original active turn, and verifies it stopped before switching monitoring. If stopping fails, check the reported new session before retrying.
- c opens persistent configuration
- r reloads sessions
- q or Ctrl-C opens the exit prompt. Choose `b` for background monitoring, `x` to close, or Esc to return.

## Watching concurrent operations

The top bar follows the highlighted job. When the highlight is elsewhere, active resumes take priority. Each row has its own status and elapsed time. The right pane shows only the highlighted session's messages, last probe and handoff details. The two lists share one pane in narrow terminals. Use the left and right arrows to switch.

A resume connects to the daemon, checks the source, creates the destination, sends the prompt, and waits for the first reply. An active source adds two steps to interrupt its captured turn and confirm the stop. For example, `resuming 5/7` means SFDC is waiting for the first reply before it can stop the source. The gauge counts completed steps. The timer next to the 120-second limit starts when the daemon acknowledges the new turn. Idle sources finish in five steps. Fast responses may skip past several steps in one screen refresh.

Different sessions can probe and resume concurrently. Each source and its pending replacement share one operation until handoff completes. Automatic checks defer while four or more probes are running. Manual probes can still start on other sessions. Reloads preserve the highlighted ID. Leaving a source highlighted follows its successful replacement. Moving elsewhere keeps the new highlight. Removing a session from Monitoring during a handoff disables the transfer of monitoring and lets the in-flight handoff finish.

## Automatic checks and handoffs

When mismatch action is set to resume, SFDC calls `thread/start` and then `turn/start` in a separate new session. It does not call Codex `thread/fork`. The new session receives the source session ID followed by `根据这个会话继续，包括subagent`. Both automatic resume and manual R capture the active source turn before starting the replacement. SFDC waits up to 120 seconds after the server acknowledges the new turn for assistant output, a tool action, or successful completion. If the response cannot be confirmed, SFDC leaves the source running and reports the destination ID for inspection. SFDC only targets the captured source turn. Other branches and their agents have independent lifetimes.

SFDC stores unconfirmed destinations in `pending_continuations` and successful handoffs in `resume_targets`. It recognizes older continuations from the session ID prompt in the loaded session list. If a known continuation is already active on this daemon, select it and press `o` to attach. SFDC skips creating a duplicate.

Each session in Monitoring is probed automatically 900 seconds after its last successful sample by default. The interval can be changed with `--interval-secs` or from Config.
Explicit audio rejection counts as a completed mismatch. A mismatch triggers a notification in both action modes. An inconclusive audio answer or an unscorable numeric sample goes through the failure path and cannot trigger automatic resume. Transient failures get up to three attempts, one second apart. After the third failure SFDC shows `Failed`, notifies and waits one interval. Automatic replacements wait one interval before their first scheduled probe.

## State and shutdown

One scheduler owns each SFDC profile. Background mode finishes active work, saves the current configuration and starts a detached monitor. Reopening SFDC lets the resident finish in-flight work before the foreground takes ownership. This can delay startup during an active check. Session deadlines, retry counts and handoff targets survive the transition. A second foreground window for the same profile exits with a message. Closing with `x` wakes blocked probe sockets and cleans up the private snapshot servers. Active resumes finish before shutdown.

A failed session index refresh keeps the previous list and retries after 2, 4, 8, 16 and then 30 seconds. Press `r` for an immediate refresh. Invalid configuration files are left intact.

Completed probes are appended to `~/.codex/stop-fucking-downgrading-codex/probes.jsonl`. Configuration is stored in `~/.codex/stop-fucking-downgrading-codex/config.json`. Existing data under `~/.codex/codex-fingerprint/` is migrated on first startup. The TUI shows the latest session messages, probe ranking, confidence when available, sample count, number count, latest absolute and relative probe time, and live probe progress.

When the current thread is not visible near the top of the session list, pass it explicitly with `--thread THREAD_ID`.

## Opening a replacement session

Select the source and press `g` to jump to its replacement, or select the new ID in Monitoring. Press `o` to attach. The first line of the continuation prompt identifies the original session. An older Codex terminal may still be connected to a different daemon and show a read-only copy. SFDC uses `codex --remote unix://PATH resume NEW_THREAD_ID` to connect directly to its configured socket. Attaching leaves the current turn running and sends no prompt.

## Codex Desktop on macOS

For a running session, Desktop and SFDC need to use the same local app-server to stop the original turn. Finish active work before quitting Desktop. From the repository root, start Desktop and SFDC with

```sh
./scripts/start-desktop
cargo run
```

The launcher connects Desktop to the local Codex daemon over a Unix socket for this launch only. It leaves a running Desktop instance alone. Use the launcher again after quitting Desktop. If you use a custom `CODEX_HOME`, pass its app-server control socket to SFDC with `--socket`.

If the current Desktop instance owns a running turn on a separate connection, SFDC refuses to create a duplicate. Stop that turn in Desktop and press `R` again, or use the shared launch above for automatic handoffs. The original session history stays intact.

Both manual and automatic resume read only thread metadata and the four latest turn headers. The app-server handles the history copy for a manual fork. This keeps large transcripts, tool output and audio out of the status requests.

## Build

The vendored `lmfpd` SDK uses native TLS with platform certificate verification for HTTPS downloads, including background reference bank refreshes. Its fingerprint scoring is unchanged. A partial ranking uses uncalibrated scores. Confidence requires three valid samples.

```bash
cargo build
cargo test
```
