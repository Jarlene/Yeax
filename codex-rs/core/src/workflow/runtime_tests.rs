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
use core_test_support::responses::mount_sse_once;
use core_test_support::responses::sse;
use core_test_support::responses::start_mock_server;
use pretty_assertions::assert_eq;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_agent_runs_real_child_and_tracks_its_terminal_turn() -> anyhow::Result<()> {
    let server = start_mock_server().await;
    mount_sse_once(
        &server,
        sse(vec![
            ev_response_created("child"),
            ev_assistant_message("child-message", "child answer"),
            ev_completed_with_tokens("child", 123),
        ]),
    )
    .await;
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
          complete(r.output);
        "#.into(),
        script_path: None,
        args: serde_json::json!({}),
        effort: None,
        agent_budget: Some(1),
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
    assert_eq!(snapshot.budget.spent, 1);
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
