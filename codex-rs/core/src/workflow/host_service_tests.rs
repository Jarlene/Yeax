//! Tests for the workflow host service.

use super::*;

use serde_json::json;
use tempfile::TempDir;
use tokio::sync::oneshot;

use crate::workflow::paths::WorkflowPaths;
use crate::workflow::tracker::RunStatus;
use crate::workflow::tracker::Tracker;

struct FakeSpawner {
    result: Result<AgentResult, HostError>,
}

impl AgentSpawner for FakeSpawner {
    fn resolve_workflow(&self, name: &str) -> Result<String, HostError> {
        Ok(format!("script:{name}"))
    }

    fn spawn_agent(&self, request: SpawnRequest) -> SpawnFuture {
        let result = self.result.clone();
        if let Ok(agent) = &result {
            let mut tracker = lock(&request.tracker);
            tracker.agent_started(
                &agent.agent_id,
                request.opts.label.unwrap_or_default(),
                request.phase,
                now_ms(),
            );
            tracker.agent_finished(
                &agent.agent_id,
                super::super::tracker::AgentPhase::Completed,
                agent.tokens_used,
                now_ms(),
            );
        }
        Box::pin(async move { result })
    }

    fn git_diff_since<'a>(
        &'a self,
        commit: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<String, HostError>> {
        Box::pin(async move { Ok(format!("diff:{commit}")) })
    }
}

fn harness(
    result: Result<AgentResult, HostError>,
) -> (TempDir, WorkflowHostService, Arc<Mutex<Tracker>>, Store) {
    let temp = TempDir::new().expect("temp");
    let codex_home = temp.path().join("codex-home");
    std::fs::create_dir_all(codex_home.join("workflows")).expect("home");
    let paths = Arc::new(
        WorkflowPaths::resolve_with_git_root(codex_home, Some(temp.path()), "session-1", None)
            .expect("paths"),
    );
    let store = Store::new(paths.session_root().to_path_buf());
    store
        .create_run(
            "wf_1",
            "demo",
            "demo objective",
            "fn main() {}",
            "{}",
            None,
            1,
        )
        .expect("run");
    let tracker = Arc::new(Mutex::new(Tracker::new(
        "wf_1",
        "demo",
        "demo objective",
        vec!["Plan".into()],
        Some(4),
        true,
        1,
    )));
    let registry = Arc::new(WorkflowRegistry::new(Arc::clone(&paths)).expect("registry"));
    let service = WorkflowHostService::new(
        "wf_1".into(),
        Arc::clone(&tracker),
        store.clone(),
        registry,
        Arc::new(FakeSpawner { result }),
        CancellationToken::new(),
        2,
    );
    (temp, service, tracker, store)
}

#[tokio::test]
async fn reserve_and_release_update_the_budget_view() {
    let (_temp, service, tracker, _store) = harness(Err(HostError::Cancelled));
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::ReserveAgentCalls {
        count: 2,
        reply: tx,
    });
    rx.await.expect("reply").expect("reserve");
    assert_eq!(lock(&tracker).snapshot().budget.reserved, 2);

    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::ReleaseAgentCalls {
        count: 1,
        reply: tx,
    });
    rx.await.expect("reply").expect("release");
    assert_eq!(lock(&tracker).snapshot().budget.reserved, 1);
}

#[tokio::test]
async fn the_logical_agent_call_cap_is_enforced() {
    let (_temp, service, _tracker, _store) = harness(Err(HostError::Cancelled));
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::ReserveAgentCalls {
        count: MAX_AGENT_BUDGET * 2 + 1,
        reply: tx,
    });
    let error = rx.await.expect("reply").expect_err("quota");
    assert!(matches!(error, HostError::AgentCallQuotaExceeded { .. }));
}

#[tokio::test]
async fn phase_log_and_telemetry_land_in_the_snapshot() {
    let (_temp, service, tracker, _store) = harness(Err(HostError::Cancelled));
    service.dispatch(WorkflowHostRequest::Phase {
        title: "Research".into(),
        replayed: false,
    });
    service.dispatch(WorkflowHostRequest::Log {
        message: "hello".into(),
        replayed: false,
    });
    service.dispatch(WorkflowHostRequest::Telemetry {
        name: "tokens".into(),
        fields: json!({"n": 3}),
        replayed: false,
    });
    let snapshot = lock(&tracker).snapshot();
    assert_eq!(snapshot.current_phase.as_deref(), Some("Research"));
    assert_eq!(snapshot.last_event.as_deref(), Some("tokens"));
    assert!(snapshot.history.iter().any(|row| row.kind == "log"));
}

#[tokio::test]
async fn budget_query_returns_the_tracker_view() {
    let (_temp, service, _tracker, _store) = harness(Err(HostError::Cancelled));
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::BudgetQuery { reply: tx });
    let budget = rx.await.expect("reply").expect("budget");
    assert_eq!(budget.total, Some(4));
    assert_eq!(budget.remaining, Some(4));
}

#[tokio::test]
async fn scratch_files_round_trip_inside_the_run() {
    let (_temp, service, _tracker, _store) = harness(Err(HostError::Cancelled));
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::WriteScratchFile {
        name: "report.md".into(),
        content: "# report\n".into(),
        reply: tx,
    });
    let path = rx.await.expect("reply").expect("write");
    assert_eq!(path, "scratch/report.md");

    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::ReadScratchFile {
        name: "report.md".into(),
        reply: tx,
    });
    assert_eq!(rx.await.expect("reply").expect("read"), "# report\n");

    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::ReadScratchFile {
        name: "../escape".into(),
        reply: tx,
    });
    assert!(rx.await.expect("reply").is_err());
}

#[tokio::test]
async fn templates_render_and_unknown_names_fail() {
    let (_temp, service, _tracker, _store) = harness(Err(HostError::Cancelled));
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::RenderTemplate {
        name: "plan".into(),
        vars: json!({"objective": "ship"}),
        reply: tx,
    });
    let rendered = rx.await.expect("reply").expect("render");
    assert!(rendered.contains("ship"));

    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::RenderTemplate {
        name: "nope".into(),
        vars: json!({}),
        reply: tx,
    });
    assert!(rx.await.expect("reply").is_err());
}

#[tokio::test]
async fn spawn_agent_returns_the_spawner_result() {
    let (_temp, service, tracker, _store) = harness(Ok(AgentResult {
        agent_id: "agent-1".into(),
        success: true,
        output: json!({"greeting": "hi"}),
        cancelled: false,
        tokens_used: 5,
        duration_ms: 10,
    }));
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::SpawnAgent {
        opts: AgentOpts {
            prompt: "say hi".into(),
            label: Some("greeter".into()),
            phase: Some("Greet".into()),
            ..AgentOpts::default()
        },
        reply: tx,
    });
    let result = rx.await.expect("reply").expect("spawn");
    assert_eq!(result.agent_id, "agent-1");
    let snapshot = lock(&tracker).snapshot();
    let agent = &snapshot.agents[0];
    assert_eq!(agent.label, "greeter");
    assert_eq!(agent.agent_id, result.agent_id);
    assert_eq!(agent.workflow_phase.as_deref(), Some("Greet"));
    assert_eq!(agent.tokens_used, result.tokens_used);
}

#[tokio::test]
async fn cancelled_runs_reject_new_spawns() {
    let temp = TempDir::new().expect("temp");
    let codex_home = temp.path().join("codex-home");
    std::fs::create_dir_all(codex_home.join("workflows")).expect("home");
    let paths = Arc::new(
        WorkflowPaths::resolve_with_git_root(codex_home, Some(temp.path()), "s", None)
            .expect("paths"),
    );
    let store = Store::new(paths.session_root().to_path_buf());
    let tracker = Arc::new(Mutex::new(Tracker::new(
        "wf_1",
        "demo",
        "objective",
        vec![],
        Some(1),
        true,
        1,
    )));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let service = WorkflowHostService::new(
        "wf_1".into(),
        tracker,
        store,
        Arc::new(WorkflowRegistry::new(paths).expect("registry")),
        Arc::new(FakeSpawner {
            result: Ok(AgentResult {
                agent_id: "never".into(),
                success: true,
                output: json!(null),
                cancelled: false,
                tokens_used: 0,
                duration_ms: 0,
            }),
        }),
        cancel,
        2,
    );
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::SpawnAgent {
        opts: AgentOpts::default(),
        reply: tx,
    });
    assert!(matches!(
        rx.await.expect("reply"),
        Err(HostError::Cancelled)
    ));
}

#[tokio::test]
async fn resolve_and_diff_delegate_to_the_spawner() {
    let (_temp, service, _tracker, _store) = harness(Err(HostError::Cancelled));
    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::ResolveWorkflow {
        name: "hello".into(),
        reply: tx,
    });
    assert_eq!(rx.await.expect("reply").expect("resolve"), "script:hello");

    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::GitDiffSince {
        commit: "abc".into(),
        reply: tx,
    });
    assert_eq!(rx.await.expect("reply").expect("diff"), "diff:abc");
}

#[tokio::test]
async fn tracker_starts_active_with_the_configured_budget() {
    let (_temp, _service, tracker, _store) = harness(Err(HostError::Cancelled));
    let snapshot = lock(&tracker).snapshot();
    assert_eq!(snapshot.status, RunStatus::Active);
    assert_eq!(snapshot.budget.total, Some(4));
}

#[tokio::test]
async fn unsupported_agent_opts_fail_before_spawning_with_the_field_name() {
    let (_temp, service, _tracker, _store) = harness(Err(HostError::Cancelled));
    let cases = [(
        AgentOpts {
            capability_mode: Some("unknown".into()),
            ..AgentOpts::default()
        },
        "capability_mode",
    )];
    for (opts, field) in cases {
        let (tx, rx) = oneshot::channel();
        service.dispatch(WorkflowHostRequest::SpawnAgent { opts, reply: tx });
        let error = rx.await.expect("reply").expect_err("unsupported field");
        assert_eq!(
            error.to_string(),
            format!("unsupported in this context: {field}")
        );
    }

    let (tx, rx) = oneshot::channel();
    service.dispatch(WorkflowHostRequest::SpawnAgent {
        opts: AgentOpts {
            isolation_worktree: false,
            ..AgentOpts::default()
        },
        reply: tx,
    });
    assert!(matches!(
        rx.await.expect("reply"),
        Err(HostError::Cancelled)
    ));
}

#[tokio::test]
async fn reservation_requires_a_durable_checkpoint_and_rolls_back_on_error() {
    let (_temp, service, tracker, store) = harness(Err(HostError::Cancelled));
    let state = store.run_layout("wf_1").unwrap().state_path();
    std::fs::create_dir(&state).unwrap();
    assert!(service.reserve_calls(2).is_err());
    assert_eq!(lock(&tracker).snapshot().budget.reserved, 0);
    assert_eq!(*lock(&service.admitted_agent_calls), 0);
    std::fs::remove_dir(&state).unwrap();
    service.reserve_calls(2).unwrap();
    assert_eq!(store.read_state("wf_1").unwrap().unwrap().agents_used, 2);
}

#[tokio::test]
async fn replay_does_not_duplicate_history() {
    let (_temp, service, tracker, _) = harness(Err(HostError::Cancelled));
    service.dispatch(WorkflowHostRequest::Log {
        message: "old".into(),
        replayed: true,
    });
    service.dispatch(WorkflowHostRequest::Telemetry {
        name: "old".into(),
        fields: json!({}),
        replayed: true,
    });
    assert!(lock(&tracker).snapshot().history.is_empty());
}

#[test]
fn workflow_capability_aliases_normalize_before_tool_selection() {
    for (canonical, aliases) in [
        (
            "read-only",
            &["readonly", "readOnly", "read_only", "ReadOnly"][..],
        ),
        (
            "read-write",
            &["readwrite", "readWrite", "read_write", "ReadWrite"],
        ),
        ("execute", &["Execute", "EXECUTE"]),
        ("all", &["All", "ALL"]),
    ] {
        assert_eq!(canonical_capability_mode(canonical), Some(canonical));
        for alias in aliases {
            assert_eq!(canonical_capability_mode(alias), Some(canonical));
        }
    }
    assert_eq!(canonical_capability_mode("unknown"), None);
}

#[test]
fn workflow_diff_marks_truncation_at_utf8_boundary() {
    let prefix = "x".repeat(256 * 1024 - 1);
    let exact = format!("{prefix}y");
    assert_eq!(diff_text(exact.as_bytes()), exact);
    assert_eq!(
        diff_text(format!("{prefix}字").as_bytes()),
        format!("{prefix}\n… [diff truncated]")
    );
}

#[test]
fn workflow_capability_intersection_never_widens_either_source() {
    for (a, b, expected) in [
        (None, None, None),
        (Some("readOnly"), None, Some("read-only")),
        (Some("execute"), Some("all"), Some("execute")),
        (Some("all"), Some("read-write"), Some("read-write")),
        (Some("read-only"), Some("all"), Some("read-only")),
        (Some("execute"), Some("read-write"), Some("read-only")),
        (Some("execute"), Some("read-only"), Some("read-only")),
        (Some("read-write"), Some("read-only"), Some("read-only")),
        (Some("read-write"), Some("read_write"), Some("read-write")),
        (Some("execute"), Some("execute"), Some("execute")),
    ] {
        for (requested, ceiling) in [(a, b), (b, a)] {
            let mode = intersect_capability_modes(requested, ceiling).unwrap();
            assert_eq!(mode.as_deref(), expected);
        }
    }
    assert!(intersect_capability_modes(Some("unknown"), Some("all")).is_err());
    assert!(intersect_capability_modes(None, Some("unknown")).is_err());
}
