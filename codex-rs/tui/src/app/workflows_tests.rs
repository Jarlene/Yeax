//! Tests for the TUI workflow view.

use super::WorkflowCommand;
use super::WorkflowCommandError;
use super::WorkflowRequest;
use super::WorkflowStartArgs;
use super::build_workflow_request;
use super::parse_workflow_command;
use super::render_request_error;

use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::RequestId;
use serde_json::json;

fn start(args: WorkflowStartArgs) -> WorkflowCommand {
    WorkflowCommand::Start(args)
}

#[test]
fn parses_runs_and_list_as_completed_inclusive_lists() {
    for input in ["runs", "list"] {
        assert_eq!(
            parse_workflow_command(input),
            Ok(WorkflowCommand::Runs {
                include_completed: true
            })
        );
    }
    assert_eq!(parse_workflow_command(""), Err(WorkflowCommandError::Usage));
    assert_eq!(
        parse_workflow_command("runs extra"),
        Err(WorkflowCommandError::Usage)
    );
}

#[test]
fn parses_control_subcommands_with_optional_run_id() {
    assert_eq!(
        parse_workflow_command("pause"),
        Ok(WorkflowCommand::Runs {
            include_completed: true
        })
    );
    assert_eq!(
        parse_workflow_command("resume run-7"),
        Ok(WorkflowCommand::Resume {
            agent_budget: None,
            run_id: Some("run-7".to_string())
        })
    );
    assert_eq!(
        parse_workflow_command("stop run-8"),
        Ok(WorkflowCommand::Stop {
            run_id: Some("run-8".to_string())
        })
    );
    assert_eq!(
        parse_workflow_command("pause a b"),
        Err(WorkflowCommandError::Usage)
    );
}

#[test]
fn parses_save_with_a_required_name() {
    assert_eq!(
        parse_workflow_command("save team-probe"),
        Ok(WorkflowCommand::Save {
            name: "team-probe".to_string(),
            run_id: None
        })
    );
    assert_eq!(
        parse_workflow_command("save team-probe run-1"),
        Ok(WorkflowCommand::Save {
            name: "team-probe".to_string(),
            run_id: Some("run-1".to_string())
        })
    );
    assert_eq!(
        parse_workflow_command("save"),
        Ok(WorkflowCommand::Runs {
            include_completed: true
        })
    );
}

#[test]
fn parses_start_flags_plain_text_and_json_arguments() {
    assert_eq!(
        parse_workflow_command("hello-workflow research rust"),
        Ok(start(WorkflowStartArgs {
            name: "hello-workflow".to_string(),
            args_text: Some("research rust".to_string()),
            ..Default::default()
        }))
    );
    assert_eq!(
        parse_workflow_command(
            "hello-workflow --agent-budget 8 --effort high {\"query\": \"rust\"}"
        ),
        Ok(start(WorkflowStartArgs {
            name: "hello-workflow".to_string(),
            agent_budget: Some(8),
            effort: Some("high".to_string()),
            args: Some(json!({"query": "rust"})),
            args_text: None,
        }))
    );
    assert_eq!(
        parse_workflow_command("hello-workflow --agent-budget 0"),
        Err(WorkflowCommandError::InvalidAgentBudget("0".to_string()))
    );
    assert_eq!(
        parse_workflow_command("hello-workflow --agent-budget 1025"),
        Err(WorkflowCommandError::InvalidAgentBudget("1025".to_string()))
    );
    assert_eq!(
        parse_workflow_command("hello-workflow --agent-budget 8 --agent-budget 9"),
        Err(WorkflowCommandError::DuplicateFlag("--agent-budget"))
    );
    assert_eq!(
        parse_workflow_command("hello-workflow --bogus"),
        Err(WorkflowCommandError::UnknownFlag("--bogus".to_string()))
    );
    for input in ["{not json}", "[1, 2]", "[P0] review"] {
        let Ok(WorkflowCommand::Start(args)) =
            parse_workflow_command(&format!("hello-workflow {input}"))
        else {
            panic!("expected start");
        };
        assert_eq!(args.args_text.as_deref(), Some(input));
    }
}

#[test]
fn starts_named_workflow_directly_with_typed_arguments() {
    for (text, args) in [
        (
            "research rust --with-flags",
            json!("research rust --with-flags"),
        ),
        (r#"{"query": "rust"}"#, json!({"query":"rust"})),
    ] {
        let command =
            parse_workflow_command(&format!("demo --agent-budget=4 --effort=high {text}")).unwrap();
        let request = build_workflow_request(&command, "thread-1", None).unwrap();
        assert_eq!(request.method(), "workflow/start");
        assert_eq!(
            request,
            WorkflowRequest::Start(codex_app_server_protocol::WorkflowStartParams {
                thread_id: "thread-1".into(),
                name: "demo".into(),
                agent_budget: Some(4),
                effort: Some("high".into()),
                args: Some(args),
            })
        );
    }
}

#[test]
fn control_requests_always_carry_the_thread_id() {
    let list = build_workflow_request(
        &WorkflowCommand::Runs {
            include_completed: true,
        },
        "thread-1",
        None,
    )
    .unwrap();
    assert_eq!(
        list,
        WorkflowRequest::List(codex_app_server_protocol::WorkflowListParams {
            thread_id: "thread-1".to_string(),
            include_completed: true,
        })
    );

    let pause = build_workflow_request(
        &WorkflowCommand::Pause {
            run_id: Some("run-1".to_string()),
        },
        "thread-1",
        None,
    )
    .unwrap();
    assert_eq!(
        pause,
        WorkflowRequest::Pause(codex_app_server_protocol::WorkflowPauseParams {
            thread_id: "thread-1".to_string(),
            run_id: "run-1".to_string(),
        })
    );

    let save = build_workflow_request(
        &WorkflowCommand::Save {
            name: "team-probe".to_string(),
            run_id: Some("run-2".to_string()),
        },
        "thread-1",
        None,
    )
    .unwrap();
    assert_eq!(
        save,
        WorkflowRequest::Save(codex_app_server_protocol::WorkflowSaveParams {
            thread_id: "thread-1".to_string(),
            run_id: "run-2".to_string(),
            name: "team-probe".to_string(),
        })
    );
    // The request maps to the project-scope `workflow/save` method only.
    assert_eq!(save.method(), "workflow/save");
    assert_eq!(
        save.into_client_request(RequestId::String("req".to_string())),
        ClientRequest::WorkflowSave {
            request_id: RequestId::String("req".to_string()),
            params: codex_app_server_protocol::WorkflowSaveParams {
                thread_id: "thread-1".to_string(),
                run_id: "run-2".to_string(),
                name: "team-probe".to_string(),
            },
        }
    );
}

#[test]
fn omitted_run_id_uses_the_single_active_run_or_fails() {
    assert_eq!(
        build_workflow_request(&WorkflowCommand::Stop { run_id: None }, "thread-1", None),
        Err(WorkflowCommandError::MissingRunId)
    );
    let request = build_workflow_request(
        &WorkflowCommand::Stop { run_id: None },
        "thread-1",
        Some("run-9"),
    )
    .unwrap();
    assert_eq!(
        request,
        WorkflowRequest::Stop(codex_app_server_protocol::WorkflowStopParams {
            thread_id: "thread-1".to_string(),
            run_id: "run-9".to_string(),
        })
    );
}

#[test]
fn workflow_missing_method_reports_the_incompatible_server_without_the_variant_list() {
    for (code, message) in [
        (
            -32600,
            "Invalid request: unknown variant `workflow/list`, expected one of `initialize`, `thread/start`",
        ),
        (-32601, "Method not found"),
    ] {
        let error = TypedRequestError::Server {
            method: "workflow/list".to_string(),
            source: JSONRPCErrorError {
                code,
                message: message.to_string(),
                data: None,
            },
        };
        let lines = render_request_error(&error).join(" ");
        assert!(lines.contains("workflow/list"));
        assert!(lines.contains("--no-daemon"));
        assert!(!lines.contains("initialize"));
    }
}

#[test]
fn renders_stable_server_error_codes_and_details() {
    let error = TypedRequestError::Server {
        method: "workflow/pause".to_string(),
        source: JSONRPCErrorError {
            code: -32602,
            message: "no such run".to_string(),
            data: Some(json!({
                "code": "workflow_control_unknown_run",
                "detail": "run-404"
            })),
        },
    };
    assert_eq!(
        render_request_error(&error),
        vec![
            "workflow/pause failed: workflow_control_unknown_run (no such run)".to_string(),
            "detail: run-404".to_string(),
        ]
    );
}

#[test]
fn unregistered_or_missing_error_data_renders_as_unknown() {
    for data in [
        None,
        Some(json!({"code": "workflow_internal_error"})),
        Some(json!("not an object")),
    ] {
        let error = TypedRequestError::Server {
            method: "workflow/list".to_string(),
            source: JSONRPCErrorError {
                code: -32603,
                message: "boom".to_string(),
                data,
            },
        };
        assert_eq!(
            render_request_error(&error),
            vec!["workflow/list failed: unknown (boom)".to_string()]
        );
    }
}

#[test]
fn transport_and_deserialize_errors_stay_local_and_do_not_fake_run_state() {
    let transport = TypedRequestError::Transport {
        method: "workflow/list".to_string(),
        source: std::io::Error::other("pipe closed"),
    };
    assert_eq!(
        render_request_error(&transport),
        vec!["workflow/list transport error: pipe closed".to_string()]
    );
    let deserialize = TypedRequestError::Deserialize {
        method: "workflow/list".to_string(),
        source: serde_json::from_str::<serde_json::Value>("{").unwrap_err(),
    };
    assert!(
        render_request_error(&deserialize)[0].starts_with("workflow/list response decode error:")
    );
}

#[test]
fn workflow_resume_forwards_the_higher_budget() {
    for input in [
        "resume run-1 --agent-budget 128",
        "RESUME --agent-budget=128 run-1",
    ] {
        let cmd = parse_workflow_command(input).unwrap();
        assert_eq!(
            build_workflow_request(&cmd, "thread-1", None).unwrap(),
            WorkflowRequest::Resume(codex_app_server_protocol::WorkflowResumeParams {
                thread_id: "thread-1".into(),
                run_id: "run-1".into(),
                agent_budget: Some(128),
            })
        );
    }
    assert!(parse_workflow_command("resume run-1 --agent-budget 1025").is_err());
}

#[test]
fn workflow_completions_cover_catalog_and_remaining_flags() {
    let list = codex_app_server_protocol::WorkflowListResponse {
        catalog: vec![],
        runs: vec![],
        snapshots: vec![],
        names: vec!["deep-research".into()],
    };
    assert_eq!(
        super::completions("/workflow de", &list, &["high".into()]),
        vec!["/workflow deep-research "]
    );
    assert_eq!(
        super::completions(
            "/workflow deep-research --effort=high ",
            &list,
            &["high".into()]
        ),
        vec!["/workflow deep-research --effort=high --agent-budget "]
    );
    assert_eq!(
        super::completions(
            "/workflow deep-research --effort h",
            &list,
            &["high".into()]
        ),
        vec!["/workflow deep-research --effort high "]
    );
    assert!(
        super::completions(
            "/workflow deep-research some prompt ",
            &list,
            &["high".into()]
        )
        .is_empty()
    );
}

#[test]
fn workflow_accepts_name_before_control() {
    for op in ["pause", "resume", "stop", "save"] {
        assert_eq!(
            parse_workflow_command(&format!("review {op}")),
            parse_workflow_command(&format!("{op} review"))
        );
    }
}
