use super::*;
use crate::workflow::tracker::AgentRow;
use serde_json::json;

struct NeverRun;

impl WorkflowRunRunner for NeverRun {
    fn start(&self, _: RunContext) -> RunFuture {
        panic!("restoration must not execute a workflow");
    }
}

#[test]
fn restores_terminal_and_paused_runs_and_cancels_orphan_agents() {
    let dir = tempfile::tempdir().expect("home");
    let paths = Arc::new(
        WorkflowPaths::resolve_with_git_root(dir.path().to_owned(), None, "sess", None)
            .expect("paths"),
    );
    let store = Store::new(paths.session_root().to_owned());
    for (id, status) in [
        ("wf_1", RunStatus::Active),
        ("wf_2", RunStatus::Complete),
        ("wf_3", RunStatus::UserPaused),
        ("wf_4", RunStatus::BudgetLimited),
    ] {
        store
            .create_run(
                id,
                "probe",
                "objective",
                "script",
                r#"{"query":"foo"}"#,
                Some("high"),
                10,
            )
            .expect("run");
        let mut state = RunState::new(status, Some(4), 20);
        state.current_phase = Some("Plan".into());
        state.phases = vec!["Plan".into()];
        state.agents_used = 3;
        state.revision = 8;
        if status == RunStatus::Active {
            state.agents.push(AgentRow {
                agent_id: "agent".into(),
                model: None,
                label: "research".into(),
                phase: AgentPhase::Running,
                workflow_phase: Some("Plan".into()),
                started_at_ms: 11,
                finished_at_ms: None,
                activity: None,
                context_tokens: None,
                context_window: None,
                tokens_used: 10,
            });
        }
        store.write_state(id, &state).expect("state");
        store
            .update_manifest_status(id, status, 20)
            .expect("manifest");
    }
    let bad = store
        .create_run("wf_bad", "bad", "objective", "script", "{}", None, 10)
        .expect("bad");
    std::fs::write(bad.state_path(), b"broken").expect("corrupt");
    let manager = WorkflowManager::new(paths, Arc::new(NeverRun));
    assert_eq!(manager.list_runs(true).len(), 4);
    assert_eq!(manager.active_count(), 0);
    let interrupted = manager.snapshot("wf_1").expect("orphaned");
    assert_eq!(interrupted.status, RunStatus::Interrupted);
    assert_eq!(interrupted.active_agents, 0);
    assert_eq!(interrupted.agents[0].phase, AgentPhase::Cancelled);
    assert!(interrupted.revision > 8);
    assert_eq!(
        store
            .read_state("wf_1")
            .expect("read")
            .expect("state")
            .status,
        RunStatus::Interrupted
    );
    assert_eq!(
        manager.snapshot("wf_2").expect("done").status,
        RunStatus::Complete
    );
    let paused = manager.snapshot("wf_3").expect("paused");
    assert_eq!(paused.status, RunStatus::UserPaused);
    assert_eq!(paused.budget.remaining, Some(1));
    assert_eq!(paused.current_phase.as_deref(), Some("Plan"));
    assert_eq!(manager.args_copy_for("wf_3"), Some(json!({"query":"foo"})));
    assert_eq!(manager.resumable(), vec!["wf_3", "wf_4"]);
}
