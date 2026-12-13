//! Background workflow runtime.
//!
//! Implemented here: engine integration, four-scope registry, path/persistence
//! primitives, tracker, schema contract, admission/gate, request routing, the
//! typed control-error contract, the run lifecycle orchestrator, the host
//! service, and the child-agent spawn hub. The `workflow` tool lives in
//! `tools::handlers::workflow`; the app-server and TUI surfaces are wired
//! through the protocol crate.

pub(crate) mod admission;
pub(crate) mod assets;
pub(crate) mod authoring;
#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod failures_tests;
pub(crate) mod gate;
pub(crate) mod host_service;
pub(crate) mod listing;
pub(crate) mod manager;
pub(crate) mod notify;
pub(crate) mod outcome_hub;
pub(crate) mod paths;
pub(crate) mod persist;
pub(crate) mod registry;
mod reminders;
pub(crate) mod request_service;
pub(crate) mod run_manager;
pub(crate) mod runtime;
pub(crate) mod schema_contract;
pub(crate) mod store;
#[cfg(test)]
mod testing;
pub(crate) mod tracker;

pub use manager::WorkflowControlError;
pub use paths::WorkflowPathError;
pub(crate) use paths::WorkflowPaths;
pub use registry::WorkflowListing;
pub(crate) use request_service::{RequestService, WorkflowRequest};
pub use run_manager::WorkflowManager;
pub use run_manager::WorkflowRunSummary;

use manager::WorkflowLimits;
use run_manager::WorkflowManager as Manager;
use std::sync::Arc;

pub async fn manager_for_thread(
    thread: &crate::CodexThread,
) -> Result<Arc<Manager>, WorkflowControlError> {
    manager_for_session(&thread.session).await
}

/// Same cache, reachable from inside a tool invocation where only the
/// `Arc<Session>` is available.
pub(crate) async fn manager_for_session(
    session: &Arc<crate::session::session::Session>,
) -> Result<Arc<Manager>, WorkflowControlError> {
    session
        .workflow_manager
        .get_or_try_init(|| async {
            let paths = session.workflow_paths().await?;
            // Install/upgrade the compiled-in bundled scripts and prompt templates
            // before the registry scans `bundled_dir`, so a fresh session sees the
            // shipped assets without a separate setup step.
            if let Err(error) = assets::ensure_bundled_assets(paths.bundled_dir()) {
                tracing::warn!(
                    error = %error,
                    bundled_dir = %paths.bundled_dir().display(),
                    "workflow bundled asset install failed"
                );
            }
            if let Err(error) = assets::refresh_remote(
                paths.bundled_dir(),
                session.get_config().await.http_client_factory(),
            )
            .await
            {
                tracing::warn!(error = %error, "using cached workflows after bundle update failed");
            }
            let limits = WorkflowLimits::from_config(Some(&session.workflow_config().await));
            let state = session
                .services
                .local_agent_runtime
                .thread_manager_state()
                .map_err(|error| WorkflowControlError::Unavailable(error.to_string()))?;
            let anchor = state
                .get_thread(session.thread_id())
                .await
                .map_err(|error| WorkflowControlError::Unavailable(error.to_string()))?;
            let manager = Arc::new(Manager::with_limits(
                paths,
                Arc::new(runtime::EngineRunner::new(anchor)),
                limits,
            ));
            notify::spawn_event_forwarder(Arc::clone(session), Arc::clone(&manager));
            Ok(manager)
        })
        .await
        .cloned()
}
