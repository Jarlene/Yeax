//! Create a host-reserved child on the invoking thread's manager.

use super::completion::AgentTurnOutcomeReporter;
use super::invocation::HostToolInvocationLookup;
use super::invocation::ToolInvocationContext;
use super::ownership::AgentRuntimeOwnership;
use super::types::HostThreadSpawnReservation;
use super::types::PreparedChildInheritance;
use crate::agent::control::AgentControlInit;
use crate::agent::control::PendingSpawn;
use crate::agent::control::SpawnOwner;
use crate::agent::control::WorkflowChildGuard;
use crate::agent::control::effective_spawn_config;
use crate::agent::control::fresh_child_history_and_tools;
use crate::agent::control::inherited_exec_policy_for_parent;
use crate::agent::history::prepare_forked_history;
use crate::agent::types::AgentMetadata;
use crate::agent::types::LiveAgent;
use crate::codex_thread::CodexThread;
use crate::session::session::AppServerClientMetadata;
use crate::thread_manager::StartThreadOptions;
use crate::thread_spawn::ChildSpawnSettings;
use crate::thread_spawn::ThreadSpawnError;
use crate::thread_spawn::ThreadSpawnResult;
use codex_history::InitialHistory;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::error::AgentErrorContext;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::protocol::ThreadSource;
use std::sync::Arc;

/// Coordination choices for a child created outside a tool invocation.
///
/// The tool path keeps [`HostChildExtras::default`] so its startup inputs stay
/// byte-for-byte identical to the pre-workflow behavior.
pub(crate) struct HostChildExtras {
    pub(crate) ownership: AgentRuntimeOwnership,
    pub(crate) outcome_reporter: Option<Arc<dyn AgentTurnOutcomeReporter>>,
    pub(crate) progress: Option<crate::workflow::runtime::ChildProgress>,
    /// Run id; `Some` registers the child in the tree's workflow registry.
    pub(crate) workflow_run: Option<String>,
    /// A completed child of this workflow whose history will seed the next one.
    pub(crate) resume_from: Option<(
        codex_protocol::ThreadId,
        codex_protocol::protocol::ThreadHistoryMode,
    )>,
}

impl Default for HostChildExtras {
    fn default() -> Self {
        Self {
            ownership: AgentRuntimeOwnership::Controller,
            outcome_reporter: None,
            progress: None,
            workflow_run: None,
            resume_from: None,
        }
    }
}

async fn prepare_spawn_inputs(
    parent: &CodexThread,
    request: ChildSpawnSettings,
    resume_from: Option<(
        codex_protocol::ThreadId,
        codex_protocol::protocol::ThreadHistoryMode,
    )>,
) -> Result<(
    StartThreadOptions,
    PreparedChildInheritance,
    AppServerClientMetadata,
)> {
    let runtime = &parent.session.services.local_agent_runtime;
    let _membership = runtime.admit_start()?;
    let state = runtime.upgrade()?;
    let ChildSpawnSettings {
        config,
        source,
        options,
    } = request;
    let caller = parent.session.thread_id;
    let instructions = parent.session.inherited_instructions().await;
    let snapshot = options.environments.as_ref().ok_or_else(|| {
        CodexErr::InvalidRequest("prepared spawn requires captured environments".into())
    })?;
    let version = parent
        .multi_agent_version()
        .ok_or_else(|| CodexErr::InvalidRequest("missing invoking agent version".into()))?;
    let (initial_history, history_mode, dynamic_tools) = if options.fork_mode.is_some() {
        let mut history_source = source.clone();
        if let Some((previous, _)) = resume_from
            && let codex_protocol::protocol::SessionSource::SubAgent(
                codex_protocol::protocol::SubAgentSource::ThreadSpawn {
                    parent_thread_id, ..
                },
            ) = &mut history_source
        {
            // A persisted identity is an index, not authority to read another
            // session. Verify both ownership and workflow path against the host.
            let previous_source = match state.get_thread(previous).await {
                Ok(thread) => thread.session_source.clone(),
                Err(err)
                    if matches!(
                        err.details(),
                        codex_protocol::error::CodexErrorDetails::ThreadNotFound(_)
                    ) =>
                {
                    state
                        .read_stored_thread(codex_thread_store::ReadThreadParams {
                            thread_id: previous,
                            include_archived: true,
                            include_history: false,
                        })
                        .await?
                        .source
                }
                Err(error) => return Err(error),
            };
            let scope = |origin: &codex_protocol::protocol::SessionSource| {
                origin.get_agent_path().and_then(|path| {
                    path.as_str()
                        .rsplit_once('/')
                        .map(|(parent, _)| parent.to_owned())
                })
            };
            if previous_source.parent_thread_id() != Some(caller)
                || scope(&source).is_none()
                || scope(&previous_source) != scope(&source)
            {
                return Err(CodexErr::InvalidRequest(
                    "workflow child does not belong to this run".into(),
                ));
            }
            *parent_thread_id = previous;
        }
        let (history, mode) = prepare_forked_history(
            &state,
            &history_source,
            &options,
            &config,
            version,
            resume_from.map(|(_, mode)| mode),
        )
        .await
        .map_err(|error| error.with_agent_context(AgentErrorContext::ForkHistory))?;
        (history, mode, Vec::new())
    } else {
        let (mode, tools) = fresh_child_history_and_tools(parent, &config, version).await;
        (InitialHistory::New, mode, tools)
    };
    if !std::ptr::eq(state.get_thread(caller).await?.as_ref(), parent) {
        return Err(CodexErr::ThreadNotFound(caller));
    }
    let exec_policy = inherited_exec_policy_for_parent(parent, &config).await;
    let mut thread_options = StartThreadOptions {
        inherited_multi_agent_version: Some(version),
        request_country: options.request_country,
        session_source: Some(source),
        thread_source: Some(ThreadSource::Subagent),
        initial_history,
        history_mode,
        dynamic_tools,
        disabled_plugin_ids: options.disabled_plugin_ids,
        client_mcp_extensions: parent.session.services.client_mcp_extensions.clone(),
        prompt_cache_key: parent
            .session
            .services
            .model_client
            .prompt_cache_key_policy(),
        ..StartThreadOptions::new(config)
    };
    thread_options
        .thread_extension_init
        .insert(snapshot.selected_capability_roots());
    thread_options
        .thread_extension_init
        .insert(HostToolInvocationLookup);
    thread_options.inherited_environments = options.environments;
    let client_metadata = parent.session.app_server_client_metadata().await;
    let inheritance = PreparedChildInheritance {
        spawn_service_tier: options.service_tier,
        instructions,
        exec_policy,
        originator: parent.session.originator().await,
        attachment_source: options
            .fork_mode
            .is_some()
            .then_some(resume_from.map_or(caller, |(thread, _)| thread)),
    };
    Ok((thread_options, inheritance, client_metadata))
}

async fn create_spawn_impl(
    parent: &CodexThread,
    request: ChildSpawnSettings,
    task_name: AgentPath,
    reservation: HostThreadSpawnReservation,
    extras: HostChildExtras,
    active: Option<&ToolInvocationContext>,
) -> std::result::Result<ThreadSpawnResult, ThreadSpawnError> {
    let (mut options, inheritance, client_metadata) =
        Box::pin(prepare_spawn_inputs(parent, request, extras.resume_from)).await?;
    let caller = parent.session.thread_id;
    let session_id = parent.session.session_id();
    if reservation.control.identity() != session_id
        || reservation.thread_id == caller
        || SessionId::from(reservation.thread_id) == session_id
    {
        return Err(ThreadSpawnError::Preparation(
            "reservation does not match prepared child".into(),
        ));
    }
    let runtime = &parent.session.services.local_agent_runtime;
    let membership = runtime.admit_start()?;
    let state = runtime.upgrade()?;
    if state
        .threads
        .read()
        .await
        .contains_key(&reservation.thread_id)
    {
        return Err(CodexErr::InvalidRequest(format!(
            "thread {} is already running",
            reservation.thread_id,
        ))
        .into());
    }
    options.reserved_thread_id = Some(reservation.thread_id);
    require_host_admission(extras.ownership, reservation.turn_admission.is_some())?;
    if extras.ownership == AgentRuntimeOwnership::Host {
        options
            .thread_extension_init
            .insert(AgentRuntimeOwnership::Host);
    }
    if let Some(admission) = reservation.turn_admission {
        options.thread_extension_init.insert(admission);
    }
    if let Some(accounting) = reservation.usage_accounting {
        options.thread_extension_init.insert(accounting);
    }
    if let Some(progress) = extras.progress {
        options.thread_extension_init.insert(progress);
    }
    if let Some(reporter) = extras.outcome_reporter {
        options.thread_extension_init.insert(reporter);
    }
    // Register before the thread starts: a terminal turn can never precede it.
    let workflow_path = extras
        .workflow_run
        .as_ref()
        .map(|_| runtime.reserve_workflow_path(&task_name))
        .transpose()?;
    let registration = extras.workflow_run.as_deref().map(|run_id| {
        runtime
            .workflow_children
            .register(reservation.thread_id, run_id);
        WorkflowChildGuard::new(
            Arc::clone(&runtime.workflow_children),
            reservation.thread_id,
        )
    });
    let child = Box::pin(state.spawn_host_child_thread(
        options,
        AgentControlInit::Provided {
            control: reservation.control,
            runtime: runtime.clone(),
        },
        caller,
        inheritance,
    ))
    .await
    .map_err(|error| error.with_agent_context(AgentErrorContext::ChildStartup))?;
    let pending = PendingSpawn::new(
        Arc::clone(&state),
        child.thread_id,
        membership,
        SpawnOwner::Host,
    );
    child.thread.emit_thread_ready_lifecycle().await;
    child
        .thread
        .emit_subagent_session_started(client_metadata, /*resumed_created_at*/ None)
        .await;
    if child.session_configured.forked_from_id.is_some() {
        child.thread.ensure_rollout_materialized().await;
    }
    let config = effective_spawn_config(&child.thread).await?;
    let status = child.thread.io.agent_status.borrow().clone();
    let _active = active.map(ToolInvocationContext::lock_active).transpose()?;
    let _membership = pending.disarm();
    let spawned = ThreadSpawnResult {
        agent: LiveAgent {
            thread_id: child.thread_id,
            metadata: AgentMetadata {
                agent_id: Some(child.thread_id),
                agent_path: Some(task_name.clone()),
                agent_nickname: child.thread.session_source.get_nickname(),
                agent_role: child.thread.session_source.get_agent_role(),
            },
            status,
        },
        config,
        task_name,
    };
    if let Some(slot) = workflow_path {
        slot.commit(spawned.agent.metadata.clone());
        // The workflow hub owns cleanup from this point, even when the
        // caller is dropped before the initial prompt has been delivered.
        if let Some(guard) = registration {
            guard.disarm();
        }
    }
    state.notify_thread_created(child.thread_id);
    Ok(spawned)
}

/// Existing tool entry point; signature and behavior are unchanged.
pub(super) async fn create_spawn(
    parent: &CodexThread,
    invocation: &ToolInvocationContext,
    request: ChildSpawnSettings,
    task_name: AgentPath,
    reservation: HostThreadSpawnReservation,
) -> std::result::Result<ThreadSpawnResult, ThreadSpawnError> {
    create_spawn_impl(
        parent,
        request,
        task_name,
        reservation,
        HostChildExtras::default(),
        Some(invocation),
    )
    .await
}

/// Background host entry point: no tool invocation owns the child.
pub(crate) async fn create_host_child(
    parent: &CodexThread,
    settings: ChildSpawnSettings,
    task_name: AgentPath,
    reservation: HostThreadSpawnReservation,
    extras: HostChildExtras,
) -> std::result::Result<ThreadSpawnResult, ThreadSpawnError> {
    // LocalAgentControl::send resolves the author even when the workflow
    // starts from the TUI before any regular agent tool has initialized it.
    parent
        .session
        .services
        .local_agent_runtime
        .register_session_root(
            parent.session.thread_id,
            parent.session_source.parent_thread_id(),
        );
    Box::pin(create_spawn_impl(
        parent,
        settings,
        task_name,
        reservation,
        extras,
        None,
    ))
    .await
}

/// A host-owned child runs turns outside any parent turn, so it must always
/// carry a turn-admission permit. Controller-owned (tool) children inherit the
/// parent turn and do not need one.
fn require_host_admission(
    ownership: AgentRuntimeOwnership,
    has_admission: bool,
) -> std::result::Result<(), ThreadSpawnError> {
    if ownership == AgentRuntimeOwnership::Host && !has_admission {
        return Err(ThreadSpawnError::InvalidRequest(
            "host-owned child requires turn_admission".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "spawn_tests.rs"]
mod tests;
