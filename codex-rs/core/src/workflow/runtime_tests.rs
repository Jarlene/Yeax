use super::*;
use crate::ThreadManager;
use crate::config::ConfigBuilder;
use crate::thread_manager::StartThreadOptions;
use crate::workflow::run_manager::LaunchRequest;
use crate::workflow::tracker::RunStatus;
use codex_features::Feature;
use codex_login::CodexAuth;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use pretty_assertions::assert_eq;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_agent_runs_real_child_and_tracks_its_terminal_turn() -> anyhow::Result<()> {
    run_workflow_child(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_resume_reuses_the_original_child_history_and_model() -> anyhow::Result<()> {
    run_workflow_child(true).await
}

async fn run_workflow_child(resume: bool) -> anyhow::Result<()> {
    let server = start_mock_server().await;
    let mut replies = vec![sse(vec![
        ev_response_created("child"),
        ev_assistant_message("child-message", "child answer"),
        ev_completed_with_tokens("child", 123),
    ])];
    if resume {
        replies.push(sse(vec![
            ev_response_created("continued"),
            ev_assistant_message("continued-message", "child answer continued"),
            ev_completed_with_tokens("continued", 42),
        ]));
    }
    let requests = mount_sse_sequence(&server, replies).await;
    let home = tempfile::tempdir()?;
    let mut config = ConfigBuilder::without_managed_config_for_tests()
        .codex_home(home.path().to_path_buf())
        .build()
        .await?;
    config.features.enable(Feature::MultiAgentV2)?;
    config.model_provider.base_url = Some(format!("{}/v1", server.uri()));
    let manager = ThreadManager::with_models_provider_and_home_for_tests(
        CodexAuth::from_api_key("dummy"),
        config.model_provider.clone(),
        home.path().to_path_buf(),
        Arc::new(codex_exec_server::EnvironmentManager::default_for_tests()),
    );
    let parent = manager
        .start_thread(StartThreadOptions::new(config))
        .await?
        .thread;
    let workflows = crate::workflow::manager_for_thread(&parent).await?;
    let launch = workflows.launch(LaunchRequest {
        enabled: true,
        name: "check".into(),
        objective: "verify child".into(),
        script: r#"
          let meta = #{ name: "check", description: "verify child" };
          phase("Research");
          let r = agent("Reply with child answer.", #{ label: "researcher", capability_mode: "read-only" });
          if args.resume {
            let next = agent("Continue from your answer.", #{ resume_from: r.agent_id, label: "continuation" });
            complete(next.output);
          }
          complete(r.output);
        "#.into(),
        script_path: None,
        args: serde_json::json!({"resume":resume}),
        effort: None,
        agent_budget: Some(if resume {2} else {1}),
        phases: vec!["Research".into()],
    })?;
    let snapshot = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let snapshot = workflows.snapshot(&launch.run_id).expect("run");
            if snapshot.status != RunStatus::Active {
                break snapshot;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_eq!(snapshot.status, RunStatus::Complete, "{snapshot:?}");
    assert_eq!(snapshot.active_agents, 0);
    assert_eq!(snapshot.budget.spent, if resume { 2 } else { 1 });
    if resume {
        let turns = requests.requests();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].body_json()["model"], turns[1].body_json()["model"]);
        assert!(
            turns[1]
                .input()
                .iter()
                .any(|message| message.to_string().contains("child answer"))
        );
        assert_eq!(snapshot.agents[1].tokens_used, 42);
        let resumed = manager
            .get_thread(ThreadId::from_string(&snapshot.agents[1].agent_id)?)
            .await?;
        assert_eq!(
            resumed.config().await.workflow_capability_mode.as_deref(),
            Some("read-only")
        );
    }
    let agent = snapshot.agents.first().expect("child row");
    assert_eq!(agent.label, "researcher");
    assert_eq!(agent.phase, AgentPhase::Completed);
    assert_eq!(agent.tokens_used, 123);
    let child = manager
        .get_thread(ThreadId::from_string(&agent.agent_id)?)
        .await?;
    assert_ne!(child.session.thread_id, parent.session.thread_id);
    assert!(
        snapshot
            .result_summary
            .as_deref()
            .is_some_and(|text| text.contains("child answer"))
    );
    Ok(())
}

#[test]
fn workflow_live_progress_reports_context_without_consuming_the_child_queue() {
    use codex_protocol::protocol::{EventMsg, TokenCountEvent, TokenUsage, TokenUsageInfo};
    let tracker = Arc::new(Mutex::new(Tracker::new(
        "wf_demo",
        "demo",
        "",
        vec![],
        Some(10),
        false,
        0,
    )));
    tracker
        .lock()
        .unwrap()
        .agent_started("kid", "child", None, 0);
    let progress = ChildProgress {
        tracker: Arc::downgrade(&tracker),
        id: "kid".into(),
    };
    progress.observe(&EventMsg::TokenCount(TokenCountEvent {
        info: Some(TokenUsageInfo {
            total_token_usage: TokenUsage {
                total_tokens: 314,
                ..Default::default()
            },
            last_token_usage: TokenUsage {
                total_tokens: 217,
                ..Default::default()
            },
            last_usage_includes_reasoning: None,
            model_context_window: Some(4096),
        }),
        rate_limits: None,
    }));
    let snapshot = tracker.lock().unwrap().snapshot();
    assert_eq!(snapshot.agents[0].tokens_used, 314);
    assert_eq!(snapshot.agents[0].context_tokens, Some(217));
    assert_eq!(snapshot.agents[0].context_window, Some(4096));
}

#[test]
fn workflow_resume_identity_survives_display_eviction_and_rejects_mismatched_origins()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let original = Identity {
        thread: ThreadId::new(),
        model: "test-model".into(),
        role: Some("researcher".into()),
        capability_mode: "execute".into(),
        worktree: Some(ThreadId::new()),
        history_mode: codex_protocol::protocol::ThreadHistoryMode::Legacy,
    };
    let id = original.thread.to_string();
    original.save(dir.path())?;
    let mut tracker = Tracker::new("wf_demo", "demo", "", vec![], Some(1024), false, 0);
    tracker.agent_started(&id, "first", None, 0);
    tracker.agent_finished(&id, AgentPhase::Completed, 0, 1);
    for n in 0..super::super::tracker::MAX_AGENT_ROWS {
        let next = n.to_string();
        tracker.agent_started(&next, "later", None, 1);
        tracker.agent_finished(&next, AgentPhase::Completed, 0, 2);
    }
    assert!(
        tracker
            .snapshot()
            .agents
            .iter()
            .all(|row| row.agent_id != id)
    );
    assert_eq!(Identity::load(dir.path(), &id, None, None)?, original);
    let mut legacy = serde_json::to_value(&original)?;
    legacy.as_object_mut().unwrap().remove("capability_mode");
    let restored: Identity = serde_json::from_value(legacy)?;
    assert_eq!(restored.capability_mode, "read-only");
    assert!(Identity::load(dir.path(), &id, Some("other"), None).is_err());
    assert!(Identity::load(dir.path(), &id, None, Some("other")).is_err());
    assert!(Identity::load(other.path(), &id, None, None).is_err());
    Ok(())
}

#[tokio::test]
async fn workflow_isolated_checkout_carries_dirty_files_and_resumes_without_overwriting()
-> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .args([
                "-c",
                "user.name=Tester",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--quiet"]);
    std::fs::write(root.join("tracked"), "base")?;
    std::fs::write(root.join("removed"), "base")?;
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "fixture"]);
    std::fs::write(root.join("tracked"), "changed")?;
    std::fs::remove_file(root.join("removed"))?;
    std::fs::write(root.join("staged"), "new")?;
    git(&["add", "staged"]);
    std::fs::write(root.join("untracked"), "local")?;
    let tree = root.join(".workflow-1");
    let fs = FileSystemSandboxPolicy::unrestricted();
    isolation::prepare(&root, &tree, &fs, false).await?;
    assert_eq!(std::fs::read_to_string(tree.join("tracked"))?, "changed");
    assert!(!tree.join("removed").exists());
    assert_eq!(std::fs::read_to_string(tree.join("staged"))?, "new");
    assert_eq!(std::fs::read_to_string(tree.join("untracked"))?, "local");
    std::fs::write(tree.join("tracked"), "isolated")?;
    isolation::prepare(&root, &tree, &fs, true).await?;
    assert_eq!(std::fs::read_to_string(tree.join("tracked"))?, "isolated");
    assert_eq!(std::fs::read_to_string(root.join("tracked"))?, "changed");
    let nested = tree.join("src/empty");
    std::fs::create_dir_all(&nested)?;
    let linked = nested.join(".workflow-2");
    let relative = isolation::prepare(&nested, &linked, &fs, false).await?;
    assert_eq!(relative, std::path::Path::new("src/empty"));
    assert!(linked.join(&relative).is_dir());
    assert_eq!(
        isolation::prepare(&nested, &linked, &fs, true).await?,
        relative
    );
    std::fs::remove_dir(linked.join(&relative))?;
    assert!(
        isolation::prepare(&nested, &linked, &fs, true)
            .await
            .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&nested, linked.join(&relative))?;
        assert!(
            isolation::prepare(&nested, &linked, &fs, true)
                .await
                .is_err()
        );
    }
    assert_eq!(std::fs::read_to_string(linked.join("tracked"))?, "isolated");
    assert!(
        isolation::prepare(&root, &tree, &FileSystemSandboxPolicy::read_only(), true)
            .await
            .is_err()
    );
    Ok(())
}
