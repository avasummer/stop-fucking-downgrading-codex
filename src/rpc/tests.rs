use super::*;
use std::{cell::RefCell, thread};
use tungstenite::protocol::Role;

#[test]
#[ignore = "requires local app-server"]
fn check_live_activity() {
    let socket =
        crate::storage::expand_home("~/.codex/app-server-control/app-server-control.sock".into());
    let ids = load_threads(&socket, 20, &[])
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect::<Vec<_>>();
    let states = load_activity(&socket, &ids).unwrap();
    println!(
        "{:?}",
        states.iter().map(|(_, state)| state).collect::<Vec<_>>()
    );
    assert!(!states.is_empty());
}

#[test]
fn session_resume_prompt_keeps_the_source_id_and_instruction() {
    assert_eq!(
        session_resume_prompt("01a2985e-example"),
        "[01a2985e-example]\n根据这个会话继续，包括subagent"
    );
}

#[test]
fn resume_uses_distinct_sandbox_mode_and_policy_encodings() {
    let context = serde_json::json!({
        "model": "gpt-6.3-astra",
        "cwd": "/tmp/project",
        "approval_policy": "on-request",
        "sandbox_policy": {
            "type": "workspace-write",
            "writable_roots": ["/tmp/project"],
            "network_access": true
        },
        "effort": "high"
    });
    let (start, turn) = resume_params(&context).unwrap();
    assert_eq!(start["sandbox"], "workspace-write");
    assert_eq!(turn["sandboxPolicy"]["type"], "workspaceWrite");
    assert_eq!(turn["sandboxPolicy"]["writableRoots"][0], "/tmp/project");
}

#[test]
fn ordinary_forks_are_not_marked_as_continuations() {
    use serde_json::json;
    let fork = |text: &str| {
        format!(
            "{}\n{}\n",
            json!({"type":"session_meta","payload":{"forked_from_id":"origin"}}),
            json!({"type":"response_item","payload":{"role":"user","content":[{"text":text}]}})
        )
    };
    assert_eq!(
        super::fork_continuation(fork(&session_resume_prompt("origin")).as_bytes()).as_deref(),
        Some("origin")
    );
    assert!(super::fork_continuation(fork("a separate task").as_bytes()).is_none());
    assert!(super::fork_continuation(fork(&session_resume_prompt("other")).as_bytes()).is_none());
}

#[test]
fn resume_reads_only_metadata_and_bounded_turn_headers() {
    use serde_json::json;
    let mut methods = Vec::new();
    let mut call = |_, method: &str, params: serde_json::Value| {
        methods.push(method.to_owned());
        assert_eq!(params["threadId"], "src");
        Ok(match method {
            "thread/read" => {
                assert_eq!(params["includeTurns"], false);
                json!({"thread":{"id":"src","status":{"type":"active"}}})
            }
            "thread/turns/list" => {
                assert_eq!(params["sortDirection"], "desc");
                assert_eq!(params["itemsView"], "notLoaded");
                assert_eq!(params["limit"], 4);
                json!({"data":[{"id":"current","status":"inProgress"}],"nextCursor":"older"})
            }
            _ => panic!("unexpected {method}"),
        })
    };
    super::read_source("src", &mut call).unwrap();
    assert_eq!(
        super::recent_turns("src", 3, &mut call).unwrap()[0]["id"],
        "current"
    );
    assert_eq!(methods, ["thread/read", "thread/turns/list"]);
}

#[test]
fn desktop_turn_cannot_be_stopped_through_a_different_daemon() {
    use serde_json::json;
    let input = concat!(
        r#"{"type":"session_meta","payload":{"id":"src"}}"#,
        "\n",
        r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"live"}}"#,
        "\n",
        r#"{"type":"turn_context","payload":{"turn_id":"live"}}"#,
        "\n",
        r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"other"}}"#,
        "\n"
    );
    let (_, pending) = super::rollout_state(input.as_bytes(), "src").unwrap();
    assert_eq!(pending.as_deref(), Some("live"));
    for manual in [true, false] {
        let err = super::handoff(
            "src",
            &json!({"status":{"type":"notLoaded"}}),
            pending.as_deref(),
            (json!({}), json!({})),
            if manual {
                ResumeMode::History
            } else {
                ResumeMode::NewSession
            },
            &|_| {},
            &mut |_, method, _| {
                assert_eq!(method, "thread/turns/list");
                Ok(json!({"data":[{"id":"live","status":"interrupted"}]}))
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("outside this daemon"));
    }
    let stopped = input.to_owned()
        + r#"{"type":"event_msg","payload":{"type":"turn_aborted","turn_id":"live"}}"#;
    assert!(
        super::rollout_state(stopped.as_bytes(), "src")
            .unwrap()
            .1
            .is_none()
    );
    assert!(super::rollout_state(stopped.as_bytes(), "another").is_err());
}

#[test]
fn both_resume_modes_only_interrupt_after_start_and_check_stop() {
    use serde_json::json;
    for manual in [true, false] {
        for (initial, next) in [
            ("inProgress", "inProgress"),
            ("completed", "inProgress"),
            ("inProgress", "failed"),
        ] {
            let mut methods = Vec::new();
            let mut interrupted = false;
            let result = super::handoff(
                "src",
                &json!({"status":{"type":if initial == "inProgress" {"active"} else {"idle"}},
                        "modelProvider":"custom", "projectId":"project"}),
                None,
                (json!({"ephemeral":false}), json!({})),
                if manual {
                    ResumeMode::History
                } else {
                    ResumeMode::NewSession
                },
                &|_| {},
                &mut |_, method, p| {
                    methods.push(method.to_owned());
                    Ok(match method {
                        "thread/turns/list" => {
                            assert_eq!(p["itemsView"], "notLoaded");
                            assert_eq!(p["sortDirection"], "desc");
                            assert_eq!(p["limit"], 4);
                            json!({"data":[{"id":"original","status":if interrupted {"interrupted"}else{initial}}]})
                        }
                        "thread/start" => {
                            assert!(p.get("threadId").is_none());
                            assert_eq!(p["projectId"], "project");
                            assert_eq!(p["modelProvider"], "custom");
                            json!({"thread":{"id":"dst"}})
                        }
                        "thread/fork" => {
                            assert_eq!(p["threadId"], "src");
                            assert_eq!(p["ephemeral"], false);
                            assert_eq!(p["excludeTurns"], true);
                            assert_eq!(p["modelProvider"], "custom");
                            json!({"thread":{"id":"dst"}})
                        }
                        "turn/start" => {
                            assert_eq!(p["threadId"], "dst");
                            json!({"turn":{"id":"new","status":next}})
                        }
                        "turn/interrupt" => {
                            assert_eq!(p, json!({"threadId":"src","turnId":"original"}));
                            interrupted = true;
                            json!({})
                        }
                        _ => panic!(),
                    })
                },
            );
            assert_eq!(result.is_ok(), next == "inProgress");
            let mut expected = vec![
                "thread/turns/list",
                if manual {
                    "thread/fork"
                } else {
                    "thread/start"
                },
                "turn/start",
            ];
            if initial == "inProgress" && next == "inProgress" {
                expected.extend(["thread/turns/list", "turn/interrupt", "thread/turns/list"]);
            }
            assert_eq!(methods, expected);
        }
    }
}

#[test]
#[ignore = "requires a running local app-server and SFDC_TEST_THREAD"]
fn read_monitored_thread_outside_first_page() {
    let id = std::env::var("SFDC_TEST_THREAD").unwrap();
    let threads = load_threads(
        &crate::storage::expand_home("~/.codex/app-server-control/app-server-control.sock".into()),
        1,
        std::slice::from_ref(&id),
    )
    .unwrap();
    let thread = threads.iter().find(|t| t.id == id).unwrap();
    println!(
        "model={:?} title={} path={}",
        thread.model,
        thread.name.is_some() || !thread.preview.is_empty(),
        thread.path.is_some()
    );
    assert!(thread.model.is_some() && (thread.name.is_some() || !thread.preview.is_empty()));
}

#[test]
#[ignore = "read-only source status check with SFDC_TEST_THREAD"]
fn read_source_turn_status() {
    let id = std::env::var("SFDC_TEST_THREAD").unwrap();
    let mut socket = ws_connect(&crate::storage::expand_home(
        "~/.codex/app-server-control/app-server-control.sock".into(),
    ))
    .unwrap();
    initialize(&mut socket).unwrap();
    let mut call = |id, method: &str, params| rpc(&mut socket, id, method, params);
    let thread = read_source(&id, &mut call).unwrap();
    let turns = recent_turns(&id, 3, &mut call).unwrap();
    assert!(thread["turns"].as_array().is_none_or(Vec::is_empty));
    assert!(
        turns
            .iter()
            .all(|t| t["items"].as_array().is_none_or(Vec::is_empty))
    );
    println!(
        "{} status={} last={} headers={} bytes={}",
        &id[..8],
        thread["status"]["type"],
        turns.first().map(|t| &t["status"]).unwrap_or(&Value::Null),
        turns.len(),
        serde_json::to_vec(&turns).unwrap().len()
    );
}

#[test]
fn source_replaced_during_first_reply_never_receives_interrupt() {
    for new_status in ["completed", "inProgress"] {
        let mut reads = 0;
        let steps = RefCell::new(Vec::new());
        let outcome = handoff(
            "src",
            &json!({"status":{"type":"active"}}),
            Some("old"),
            (json!({}), json!({})),
            ResumeMode::NewSession,
            &|step| steps.borrow_mut().push(step),
            &mut |_, method, _| {
                Ok(match method {
                    "thread/turns/list" => {
                        reads += 1;
                        if reads == 1 {
                            json!({"data":[{"id":"old","status":"inProgress"}]})
                        } else {
                            json!({"data":[{"id":"later","status":new_status},{"id":"old","status":"completed"}]})
                        }
                    }
                    "thread/start" => json!({"thread":{"id":"new"}}),
                    "turn/start" => json!({"turn":{"id":"dest-turn","status":"completed"}}),
                    _ => panic!("unexpected request: {method}"),
                })
            },
        );
        assert_eq!(outcome.is_ok(), new_status == "completed");
        assert_eq!(
            *steps.borrow(),
            [
                ResumeStep::Creating {
                    active_source: true
                },
                ResumeStep::Sending {
                    destination: "new".into()
                },
                ResumeStep::Rechecking,
            ]
        );
    }
}

#[test]
fn event_deadline_survives_notification_noise_and_restores_socket_timeout() {
    let (a, b) = UnixStream::pair().unwrap();
    let original = Duration::from_secs(3);
    a.set_read_timeout(Some(original)).unwrap();
    let mut client = WebSocket::from_raw_socket(a, Role::Client, None);
    let writer = thread::spawn(move || {
        let mut server = WebSocket::from_raw_socket(b, Role::Server, None);
        for _ in 0..200 {
            if server.send(Message::Text("{}".into())).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
    });
    let result = read_events(
        &mut client,
        Duration::from_millis(50),
        "test response",
        |_| Ok(None::<()>),
    );
    assert!(result.unwrap_err().to_string().contains("timed out"));
    assert_eq!(client.get_ref().read_timeout().unwrap(), Some(original));
    drop(client);
    writer.join().unwrap();
}

#[test]
fn verified_handoff_reports_each_step_in_wire_order() {
    let steps = RefCell::new(Vec::new());
    let mut stopped = false;
    handoff(
            "src",&json!({"status":{"type":"active"}}),Some("old"),
            (json!({}),json!({})),ResumeMode::History,&|step| steps.borrow_mut().push(step),
            &mut |_,method,_| Ok(match method {
                "thread/turns/list"=>json!({"data":[{"id":"old","status":if stopped {"interrupted"}else{"inProgress"}}]}),
                "thread/fork"=>json!({"thread":{"id":"new"}}),
                "turn/start"=>json!({"turn":{"id":"next","status":"completed"}}),
                "turn/interrupt"=>{stopped=true;json!({})},
                _=>panic!()
            })
        ).unwrap();
    assert_eq!(
        *steps.borrow(),
        [
            ResumeStep::Creating {
                active_source: true
            },
            ResumeStep::Sending {
                destination: "new".into()
            },
            ResumeStep::Rechecking,
            ResumeStep::Interrupting,
            ResumeStep::Verifying,
        ]
    );
}
