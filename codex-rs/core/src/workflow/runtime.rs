//! In-tree engine runner for [`super::run_manager::WorkflowManager`].
//!
//! The lifecycle manager is deliberately independent of the engine. This module
//! supplies the production runner: it opens a host channel, serves the non-agent
//! host verbs through [`super::host_service::WorkflowHostService`], and runs the
//! Rhai engine on a blocking thread.
//!
//! Child-agent spawning is the one host verb that needs the session's agent
//! runtime. [`Spawner`] creates a host-owned child on the anchor thread
//! (`create_host_child`), delivers the prompt with an explicit
//! `AgentControl::send(TriggerTurn)`, and waits for the run hub to observe the
//! terminal turn.

#[path = "child.rs"]
mod child;
#[path = "isolation.rs"]
mod isolation;
use super::host_service::intersect_capability_modes;
use super::host_service::now_ms;
use super::tracker::AgentPhase;
use super::tracker::Tracker;
use crate::agent::host::AgentUsageAccounting;
use crate::agent::host::AgentUsageReport;
use crate::agent::host::UsageAccountingDecision;
use crate::agent::types::SpawnAgentForkMode;
pub(crate) use child::ChildProgress;
use child::Identity;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemAccessMode;
use codex_protocol::permissions::FileSystemSandboxKind;
use codex_protocol::permissions::FileSystemSandboxPolicy;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::MultiAgentVersion;
use codex_workflow::host::AgentResult;
use codex_workflow::host::HostError;
use codex_workflow::{Journal, WorkflowOutcome, WorkflowRunParams, run_workflow};
use futures::future::BoxFuture;
use tokio::sync::mpsc;

use crate::AgentInput;
use crate::AgentTarget;
use crate::CodexThread;
use crate::HostThreadSpawnReservation;
use crate::SendRequest;
use crate::TurnStartOptions;
use crate::agent::HostChildExtras;
use crate::agent::api::AgentTurnOutcome;
use crate::agent::create_host_child;
use crate::agent::host::AgentRuntimeOwnership;
use crate::agent::host::AgentTurnAdmission;
use crate::agent::host::AgentTurnOutcomeReporter;
use crate::agent::types::AgentMessage;
use crate::agent::types::MessageDeliveryMode;
use crate::thread_spawn::ChildSpawnTemplate;
use crate::thread_spawn::ThreadCreateRequest;
use crate::thread_spawn::capture_template_from_thread;
use crate::thread_spawn::prepare_detached_in_scope;

use super::admission::WorkflowRunAdmission;
use super::gate::WorkflowRunGate;
use super::host_service::AgentSpawner;
use super::host_service::STOP_DRAIN_TIMEOUT;
use super::host_service::SpawnFuture;
use super::host_service::SpawnRequest;
use super::host_service::WorkflowHostService;
use super::host_service::git_diff_since;
use super::manager::TaskNames;
use super::outcome_hub::PublishOutcome;
use super::outcome_hub::TurnOutcome;
use super::outcome_hub::WorkflowOutcomeHub;
use super::registry::WorkflowRegistry;
use super::run_manager::RunContext;
use super::run_manager::RunFuture;
use super::run_manager::WorkflowRunRunner;
use super::schema_contract::MAX_SCHEMA_ATTEMPTS;
use super::schema_contract::SchemaContract;
use super::store::Store;

/// Upper bound for one child turn. The run-level cancellation path is the
/// normal stop; this only keeps a wedged child from pinning the run forever.
const AGENT_TURN_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Production runner used by `manager_for_thread`.
pub(crate) struct EngineRunner {
    anchor: std::sync::Weak<CodexThread>,
}

impl EngineRunner {
    pub(crate) fn new(anchor: Arc<CodexThread>) -> Self {
        Self {
            anchor: Arc::downgrade(&anchor),
        }
    }
}

impl WorkflowRunRunner for EngineRunner {
    fn start(&self, context: RunContext) -> RunFuture {
        let Some(anchor) = self.anchor.upgrade() else {
            return Box::pin(async {
                WorkflowOutcome::Failed {
                    error: "workflow thread is no longer available".into(),
                }
            });
        };
        Box::pin(async move {
            let registry = match WorkflowRegistry::new(Arc::clone(&context.paths)) {
                Ok(registry) => Arc::new(registry),
                Err(error) => {
                    return WorkflowOutcome::Failed {
                        error: format!("workflow registry unavailable: {error}"),
                    };
                }
            };
            let store = Store::new(context.paths.session_root().to_path_buf());
            let cancel = context.cancel.clone();
            let hub = Arc::new(WorkflowOutcomeHub::with_registry(Arc::clone(
                &anchor
                    .session
                    .services
                    .local_agent_runtime
                    .workflow_children,
            )));
            let admission = Arc::new(WorkflowRunAdmission::new(
                Some(usize::from(context.max_concurrent_agents.max(1))),
                cancel.clone(),
            ));
            let gate = Arc::new(WorkflowRunGate::with_capacity(
                admission.capacity(),
                cancel.clone(),
            ));
            tracing::debug!(
                admission_capacity = admission.capacity(),
                admission_available = admission.available(),
                cancelled = admission.cancel_token().is_cancelled(),
                gate_capacity = gate.capacity(),
                gate_available = gate.available(),
                "workflow run started"
            );
            let template = match Box::pin(capture_template_from_thread(
                &anchor,
                &format!("workflow-{}", context.run_id),
                ThreadCreateRequest {
                    task_name: "workflow".to_string(),
                    fork_mode: None,
                    agent_type: None,
                    model: None,
                    reasoning_effort: None,
                    service_tier: None,
                },
            ))
            .await
            {
                Ok(template) => template,
                Err(error) => {
                    return WorkflowOutcome::Failed {
                        error: format!("workflow spawn template unavailable: {error}"),
                    };
                }
            };
            let run_dir = match context.paths.run_dir(&context.run_id) {
                Ok(dir) => dir,
                Err(error) => {
                    return WorkflowOutcome::Failed {
                        error: error.to_string(),
                    };
                }
            };
            let journal_path = run_dir.join("journal.jsonl");
            let journal = match tokio::task::spawn_blocking(move || {
                let mut journal = Journal::load(journal_path)?;
                if let Some(detail) = context.previous_failure {
                    journal.prune_trailing_host_error(&detail)?;
                }
                Ok::<_, codex_workflow::journal::JournalError>(journal)
            })
            .await
            {
                Ok(Ok(journal)) => journal,
                Ok(Err(error)) => {
                    return WorkflowOutcome::Failed {
                        error: error.to_string(),
                    };
                }
                Err(error) => {
                    return WorkflowOutcome::Failed {
                        error: error.to_string(),
                    };
                }
            };
            context
                .tracker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .reconcile_agents_used(journal.agent_reservation_count());
            let spawner = Arc::new(Spawner {
                run_dir,
                registry: Arc::clone(&registry),
                anchor: Arc::clone(&anchor),
                template,
                hub: Arc::clone(&hub),
                admission: Arc::clone(&admission),
                gate: Arc::clone(&gate),
                cancel: cancel.clone(),
                names: Arc::new(Mutex::new(HashMap::new())),
                effort: context.effort,
                allow_fork_context: context.allow_fork_context,
            });
            let (host_tx, host_rx) = mpsc::unbounded_channel();
            let host = WorkflowHostService::new(
                context.run_id.clone(),
                Arc::clone(&context.tracker),
                store,
                registry,
                spawner,
                cancel.clone(),
                context.max_concurrent_agents,
            );
            let serve = tokio::spawn(async move { host.serve(host_rx).await });
            let params = WorkflowRunParams {
                script: context.script,
                args: context.args,
                journal,
                host_tx,
                cancel: cancel.clone(),
                max_ops: WorkflowRunParams::DEFAULT_MAX_OPS,
            };
            let outcome = match tokio::task::spawn_blocking(move || run_workflow(params)).await {
                Ok(outcome) => outcome,
                Err(error) => WorkflowOutcome::Failed {
                    error: format!("workflow engine task failed: {error}"),
                },
            };
            // The engine has dropped its last sender. Consume queued events
            // before publishing the terminal snapshot, then interrupt only
            // children belonging to this run (other runs share the tree).
            let _ = serve.await;
            if cancel.is_cancelled() || hub.active_len() != 0 {
                cancel.cancel();
                drain_children(&anchor, &hub, &context.run_id).await;
            }
            anchor
                .session
                .services
                .local_agent_runtime
                .release_workflow_children(&context.run_id);
            hub.clear_run(&context.run_id);
            outcome
        })
    }
}

/// On stop: interrupt live children, drain their terminals, then release the
/// registry. A timeout keeps tombstones so late terminals never reach the
/// parent mailbox (design 02 §4.3.4).
async fn drain_children(anchor: &CodexThread, hub: &WorkflowOutcomeHub, run_id: &str) {
    let registry = Arc::clone(
        &anchor
            .session
            .services
            .local_agent_runtime
            .workflow_children,
    );
    let ids: Vec<String> = registry
        .active_ids(run_id)
        .into_iter()
        .map(|thread_id| thread_id.to_string())
        .collect();
    tracing::debug!(
        active = registry.active_len(),
        finalized = registry.finalized_len(),
        "workflow stop: draining registered children"
    );
    for id in &ids {
        if let Ok(thread_id) = ThreadId::from_string(id) {
            let _ = anchor
                .session
                .services
                .agent_control
                .interrupt(
                    anchor.session.thread_id,
                    AgentTarget::Id(thread_id),
                    MultiAgentVersion::V2,
                )
                .await;
        }
    }
    hub.begin_drain(&ids);
    if hub.wait_for_drain(&ids, STOP_DRAIN_TIMEOUT).await {
        hub.finalize_all(&ids);
    }
    for id in &ids {
        tracing::debug!(
            thread_id = %id,
            has_outcome = hub.outcome(id).is_some(),
            "workflow child drained"
        );
    }
}

struct Spawner {
    run_dir: std::path::PathBuf,
    registry: Arc<WorkflowRegistry>,
    anchor: Arc<CodexThread>,
    template: ChildSpawnTemplate,
    hub: Arc<WorkflowOutcomeHub>,
    admission: Arc<WorkflowRunAdmission>,
    gate: Arc<WorkflowRunGate>,
    cancel: tokio_util::sync::CancellationToken,
    names: Arc<Mutex<HashMap<String, TaskNames>>>,
    effort: Option<String>,
    allow_fork_context: bool,
}

impl AgentSpawner for Spawner {
    fn resolve_workflow(&self, name: &str) -> Result<String, HostError> {
        self.registry
            .resolve_by_name(name)
            .map(|workflow| workflow.script)
            .map_err(|error| HostError::Failed(error.to_string()))
    }

    fn spawn_agent(&self, request: SpawnRequest) -> SpawnFuture {
        let anchor = Arc::clone(&self.anchor);
        let template = self.template.clone();
        let hub = Arc::clone(&self.hub);
        let admission = Arc::clone(&self.admission);
        let gate = Arc::clone(&self.gate);
        let cancel = self.cancel.clone();
        let names = Arc::clone(&self.names);
        let effort = self.effort.clone();
        let run_dir = self.run_dir.clone();
        let allow_fork_context = self.allow_fork_context;
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(HostError::Cancelled);
            }
            let SpawnRequest {
                run_id,
                phase,
                tracker,
                opts,
            } = request;
            if opts.prompt.len() > 1024 * 1024 {
                return Err(HostError::Failed(
                    "agent prompt exceeds 1048576 bytes".into(),
                ));
            }
            if opts.label.as_ref().is_some_and(|s| s.len() > 256)
                || opts.phase.as_ref().is_some_and(|s| s.len() > 256)
            {
                return Err(HostError::Failed(
                    "agent label and phase must each be at most 256 bytes".into(),
                ));
            }
            if opts.fork_context && !allow_fork_context {
                return Err(HostError::Unsupported(
                    "fork_context is restricted to built-in workflows".into(),
                ));
            }
            let previous = opts
                .resume_from
                .as_deref()
                .map(|id| {
                    Identity::load(
                        &run_dir,
                        id,
                        opts.agent_type.as_deref(),
                        opts.model.as_deref(),
                    )
                })
                .transpose()?;
            let resume_from = previous.as_ref().map(|old| (old.thread, old.history_mode));
            let original_tree = previous.as_ref().and_then(|old| old.worktree);
            let fork_history = opts.fork_context || resume_from.is_some();
            let schema = match opts.output_schema.as_ref() {
                Some(schema) => Some(
                    SchemaContract::parse(schema.clone())
                        .map_err(|error| HostError::Failed(error.to_string()))?,
                ),
                None => None,
            };
            let prompt = match &schema {
                Some(contract) => format!("{}\n\n{}", opts.prompt, contract.prompt_suffix()),
                None => opts.prompt.clone(),
            };
            let _gate = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(HostError::Cancelled),
                permit = enter_gate(&gate) => permit.map_err(|error| HostError::Failed(error.to_string()))?,
            };
            let label = opts
                .label
                .clone()
                .or_else(|| opts.phase.clone())
                .or_else(|| phase.clone())
                .unwrap_or_else(|| "agent".to_string());
            let task_name = {
                let mut names = names.lock().unwrap_or_else(PoisonError::into_inner);
                names.entry(run_id.clone()).or_default().next(&label)
            };
            let scope = workflow_scope(&run_id);
            let role = previous
                .as_ref()
                .and_then(|old| old.role.clone())
                .or(opts.agent_type)
                .filter(|role| role != "general-purpose");
            let model = previous
                .as_ref()
                .map(|old| old.model.clone())
                .or(opts.model);
            let effort = opts
                .effort
                .or(effort)
                .map(|name| name.parse())
                .transpose()
                .map_err(HostError::Failed)?;
            let template = if fork_history || model.is_some() || effort.is_some() || role.is_some()
            {
                capture_template_from_thread(
                    &anchor,
                    &format!("workflow-{run_id}"),
                    ThreadCreateRequest {
                        task_name: task_name.clone(),
                        fork_mode: fork_history.then_some(SpawnAgentForkMode::FullHistory),
                        agent_type: role,
                        model,
                        reasoning_effort: effort,
                        service_tier: None,
                    },
                )
                .await
                .map_err(|error| HostError::Failed(error.to_string()))?
            } else {
                template
            };
            let (mut settings, agent_path) =
                prepare_detached_in_scope(&template, &scope, &task_name)
                    .map_err(|error| HostError::Failed(error.to_string()))?;
            let thread_id = anchor
                .session
                .services
                .local_agent_runtime
                .generate_thread_id();
            let requested = intersect_capability_modes(
                opts.capability_mode.as_deref(),
                previous.as_ref().map(|old| old.capability_mode.as_str()),
            )?;
            let ceiling = intersect_capability_modes(
                settings.config.workflow_role_capability_mode.as_deref(),
                settings.config.workflow_capability_mode.as_deref(),
            )?;
            let capability_mode =
                intersect_capability_modes(requested.as_deref(), ceiling.as_deref())?
                    .unwrap_or_else(|| "all".to_owned());
            prepare_capabilities(
                &mut settings,
                &capability_mode,
                opts.isolation_worktree || original_tree.is_some(),
                thread_id,
                original_tree,
            )
            .await?;
            tracing::debug!(
                run_id = %run_id,
                agent = ?agent_path,
                model = ?template.model(),
                role = template.role_name().unwrap_or("(default)"),
                "workflow child prepared"
            );
            let resume_config = settings.config.clone();
            let admission_provider: Arc<dyn AgentTurnAdmission> = admission.clone();
            let usage = Arc::new(ChildUsage::default());
            let mut row = ChildRow {
                tracker,
                thread_id: thread_id.to_string(),
                usage: Arc::clone(&usage),
                phase: AgentPhase::Failed,
                cancel: cancel.clone(),
            };
            row.tracker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .agent_started(row.thread_id.clone(), label, phase, now_ms());
            if let Some(model) = template.model() {
                row.tracker
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .set_agent_model(&row.thread_id, model.to_owned());
            }
            let reservation = HostThreadSpawnReservation {
                thread_id,
                control: Arc::clone(&anchor.session.services.agent_control),
                turn_admission: Some(admission_provider),
                usage_accounting: Some(usage.clone()),
            };
            let extras = HostChildExtras {
                ownership: AgentRuntimeOwnership::Host,
                outcome_reporter: Some(Arc::new(SpawnOutcomeReporter {
                    hub: Arc::clone(&hub),
                    run_id: run_id.clone(),
                    thread_id,
                    cancel: cancel.clone(),
                })),
                progress: Some(ChildProgress {
                    tracker: Arc::downgrade(&row.tracker),
                    id: row.thread_id.clone(),
                }),
                workflow_run: Some(run_id.clone()),
                resume_from,
            };
            hub.register(&run_id, &thread_id.to_string());
            let spawned = Box::pin(create_host_child(
                &anchor,
                settings,
                agent_path,
                reservation,
                extras,
            ))
            .await
            .map_err(|error| HostError::Failed(error.to_string()))?;
            let identity = Identity {
                thread: thread_id,
                role: template.role_name().map(str::to_owned),
                model: spawned.config.model,
                capability_mode,
                history_mode: spawned.config.history_mode,
                worktree: original_tree.or_else(|| opts.isolation_worktree.then_some(thread_id)),
            };
            row.tracker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set_agent_model(&row.thread_id, identity.model.clone());
            let started = Instant::now();
            let send = anchor.session.services.agent_control.send(SendRequest {
                caller: anchor.session.thread_id,
                target: AgentTarget::Id(thread_id),
                resume_config: resume_config.clone(),
                input: AgentInput::Message {
                    message: AgentMessage::Plaintext(prompt),
                    mode: MessageDeliveryMode::TriggerTurn,
                    source_tool_call_id: None,
                },
                start_options: TurnStartOptions::default(),
            });
            let send_result = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    interrupt_child(&anchor, thread_id).await;
                    hub.finalize(&thread_id.to_string());
                    return Err(HostError::Cancelled);
                }
                result = send => result,
            };
            if let Err(error) = send_result {
                interrupt_child(&anchor, thread_id).await;
                hub.finalize(&thread_id.to_string());
                return Err(HostError::Failed(format!(
                    "workflow child send failed: {error}"
                )));
            }

            let thread_key = thread_id.to_string();
            let attempt = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                attempt = hub.wait_for_attempt(&thread_key, 0, AGENT_TURN_TIMEOUT) => attempt,
            };
            let Some(mut attempt) = attempt else {
                interrupt_child(&anchor, thread_id).await;
                hub.finalize(&thread_key);
                if cancel.is_cancelled() {
                    return Err(HostError::Cancelled);
                }
                return Err(HostError::Failed(
                    "workflow child produced no terminal turn".to_string(),
                ));
            };
            // Output-schema contract: one repair turn when the first answer is
            // not valid JSON for the script's schema (design 02 section 5.4).
            let mut schema_attempts = 1u8;
            while attempt.outcome.success
                && let Some(contract) = &schema
            {
                let text = value_text(&attempt.outcome.output);
                match contract.validate_text(&text) {
                    Ok(validated) => {
                        attempt.outcome.output = validated;
                        break;
                    }
                    Err(error) => {
                        if schema_attempts >= MAX_SCHEMA_ATTEMPTS {
                            attempt.outcome.success = false;
                            attempt.outcome.output = serde_json::Value::String(format!(
                                "structured output validation failed: {error}"
                            ));
                            break;
                        }
                        schema_attempts += 1;
                        hub.note_attempt(&thread_key);
                        tracing::debug!(
                            thread_id = %thread_id,
                            attempts = hub.attempts(&thread_key),
                            "workflow child output failed schema; retrying"
                        );
                        let retry = anchor.session.services.agent_control.send(SendRequest {
                            caller: anchor.session.thread_id,
                            target: AgentTarget::Id(thread_id),
                            resume_config: resume_config.clone(),
                            input: AgentInput::Message {
                                message: AgentMessage::Plaintext(
                                    contract.retry_prompt(&[error.to_string()]),
                                ),
                                mode: MessageDeliveryMode::TriggerTurn,
                                source_tool_call_id: None,
                            },
                            start_options: TurnStartOptions::default(),
                        });
                        let send_result = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                hub.finalize(&thread_key);
                                interrupt_child(&anchor, thread_id).await;
                                return Err(HostError::Cancelled);
                            }
                            result = retry => result,
                        };
                        if let Err(error) = send_result {
                            hub.finalize(&thread_key);
                            interrupt_child(&anchor, thread_id).await;
                            return Err(HostError::Failed(format!(
                                "workflow child schema retry failed: {error}"
                            )));
                        }
                        let after_seq = attempt.seq;
                        let next = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => None,
                            attempt = hub.wait_for_attempt(&thread_key, after_seq, AGENT_TURN_TIMEOUT) => attempt,
                        };
                        let Some(next) = next else {
                            interrupt_child(&anchor, thread_id).await;
                            hub.finalize(&thread_key);
                            if cancel.is_cancelled() {
                                return Err(HostError::Cancelled);
                            }
                            return Err(HostError::Failed(
                                "workflow child produced no schema retry turn".to_string(),
                            ));
                        };
                        attempt = next;
                    }
                }
            }
            hub.finalize(&thread_key);
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let outcome = attempt.outcome;
            row.phase = if outcome.cancelled {
                AgentPhase::Cancelled
            } else if !outcome.success {
                AgentPhase::Failed
            } else {
                AgentPhase::Completed
            };
            identity.save(&run_dir)?;
            Ok(AgentResult {
                agent_id: thread_id.to_string(),
                success: outcome.success,
                output: outcome.output,
                cancelled: outcome.cancelled,
                tokens_used: usage.0.load(Ordering::Relaxed),
                duration_ms,
            })
        })
    }

    fn git_diff_since<'a>(&'a self, commit: &'a str) -> BoxFuture<'a, Result<String, HostError>> {
        Box::pin(git_diff_since(self.template.config().cwd.as_path(), commit))
    }
}

#[derive(Default)]
struct ChildUsage(AtomicU64);

impl AgentUsageAccounting for ChildUsage {
    fn report_usage(
        &self,
        report: AgentUsageReport,
    ) -> BoxFuture<'_, codex_protocol::error::Result<UsageAccountingDecision>> {
        Box::pin(async move {
            if let Some(usage) = report.usage {
                self.0
                    .fetch_add(usage.total_tokens.max(0) as u64, Ordering::Relaxed);
            }
            Ok(UsageAccountingDecision::Continue)
        })
    }
}

// Complete the row even when cancellation drops the spawn future mid-turn.
struct ChildRow {
    tracker: Arc<Mutex<Tracker>>,
    thread_id: String,
    usage: Arc<ChildUsage>,
    phase: AgentPhase,
    cancel: tokio_util::sync::CancellationToken,
}

impl Drop for ChildRow {
    fn drop(&mut self) {
        let phase = if self.cancel.is_cancelled() {
            AgentPhase::Cancelled
        } else {
            self.phase
        };
        self.tracker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .agent_finished(
                &self.thread_id,
                phase,
                self.usage.0.load(Ordering::Relaxed),
                now_ms(),
            );
    }
}

/// Keep the entire run id: concurrent runs often share the timestamp prefix.
fn workflow_scope(run_id: &str) -> String {
    let suffix = run_id.strip_prefix("wf_").unwrap_or(run_id);
    let short: String = suffix.chars().filter(char::is_ascii_hexdigit).collect();
    if short.is_empty() {
        "workflow_run".to_string()
    } else {
        format!("workflow_{short}")
    }
}

/// Prefer the non-blocking gate path; only queue when every slot is busy.
async fn enter_gate(
    gate: &WorkflowRunGate,
) -> Result<super::gate::GatePermit, super::gate::GateError> {
    match gate.try_enter() {
        Ok(permit) => Ok(permit),
        Err(super::gate::GateError::AgentLimitReached { .. }) => gate.enter().await,
        Err(error) => Err(error),
    }
}

/// Raw text of a child's terminal output for schema revalidation.
fn value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

async fn interrupt_child(anchor: &CodexThread, thread_id: ThreadId) {
    let _ = anchor
        .session
        .services
        .agent_control
        .interrupt(
            anchor.session.thread_id,
            AgentTarget::Id(thread_id),
            MultiAgentVersion::V2,
        )
        .await;
}

/// Installed on every workflow child; forwards terminals to the run hub.
struct SpawnOutcomeReporter {
    hub: Arc<WorkflowOutcomeHub>,
    run_id: String,
    thread_id: ThreadId,
    cancel: tokio_util::sync::CancellationToken,
}

impl AgentTurnOutcomeReporter for SpawnOutcomeReporter {
    fn report(&self, outcome: AgentTurnOutcome) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if outcome.thread_id != self.thread_id {
                return;
            }
            let terminal = turn_outcome(&outcome.status, self.cancel.is_cancelled());
            let published = self.hub.publish(
                &self.thread_id.to_string(),
                stable_turn_id(&outcome.turn_id),
                terminal,
            );
            if self.cancel.is_cancelled() {
                self.hub.finalize(&self.thread_id.to_string());
            }
            if matches!(published, PublishOutcome::Rejected) {
                tracing::warn!(
                    run_id = self.run_id,
                    thread_id = %self.thread_id,
                    "workflow terminal arrived after finalization"
                );
            }
        })
    }
}

fn stable_turn_id(turn_id: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    turn_id.hash(&mut hasher);
    hasher.finish()
}

fn turn_outcome(status: &AgentStatus, cancelled: bool) -> TurnOutcome {
    match status {
        AgentStatus::Completed(output) => TurnOutcome {
            success: true,
            output: completed_output(output),
            cancelled: false,
            tokens_used: 0,
        },
        AgentStatus::Errored(error) => TurnOutcome {
            success: false,
            output: serde_json::Value::String(error.clone()),
            cancelled: false,
            tokens_used: 0,
        },
        AgentStatus::Interrupted | AgentStatus::Shutdown => TurnOutcome {
            success: false,
            output: serde_json::Value::Null,
            cancelled,
            tokens_used: 0,
        },
        _ => TurnOutcome {
            success: false,
            output: serde_json::Value::Null,
            cancelled: false,
            tokens_used: 0,
        },
    }
}

fn completed_output(output: &Option<String>) -> serde_json::Value {
    match output {
        Some(text) => serde_json::Value::String(text.clone()),
        None => serde_json::Value::Null,
    }
}

/// Resolve script options against the inherited permissions. The parent
/// workspace remains readable for context, but writes in an isolated child
/// are scoped to the new checkout.
async fn prepare_capabilities(
    settings: &mut crate::thread_spawn::ChildSpawnSettings,
    mode: &str,
    isolated: bool,
    thread_id: ThreadId,
    original_tree: Option<ThreadId>,
) -> Result<(), HostError> {
    use crate::environment_selection::TurnEnvironmentState;
    use codex_protocol::protocol::EnvironmentConfigState;
    use codex_utils_path_uri::PathUri;

    let config = &mut settings.config;
    let read_only = matches!(mode, "read-only" | "execute");
    config.workflow_capability_mode = Some(mode.to_owned());
    if !read_only && !isolated {
        return Ok(());
    }
    let permissions = &mut config.permissions;
    let mut fs = permissions.file_system_sandbox_policy();
    let worktree = config
        .cwd
        .join(format!(".workflow-{}", original_tree.unwrap_or(thread_id)));
    let mut child_cwd = worktree.clone();
    if isolated {
        if settings
            .options
            .environments
            .as_ref()
            .and_then(|env| env.single_local_environment_cwd())
            .as_ref()
            != Some(&config.cwd)
        {
            return Err(HostError::Unsupported(
                "worktree isolation requires a single local environment".into(),
            ));
        }
        let relative_cwd = isolation::prepare(
            config.cwd.as_path(),
            worktree.as_path(),
            &fs,
            original_tree.is_some(),
        )
        .await?;
        child_cwd = worktree.join(relative_cwd);
    }
    if fs.kind != FileSystemSandboxKind::Restricted {
        fs = FileSystemSandboxPolicy::read_only();
    }
    for entry in &mut fs.entries {
        if entry.access == FileSystemAccessMode::Write {
            entry.access = FileSystemAccessMode::Read;
        }
    }
    if isolated && !read_only {
        fs = fs
            .with_additional_writable_roots(config.cwd.as_path(), std::slice::from_ref(&worktree));
    }
    permissions
        .set_permission_profile(PermissionProfile::from_runtime_permissions(
            &fs,
            permissions.network_sandbox_policy(),
        ))
        .map_err(|error| HostError::Failed(error.to_string()))?;
    if isolated {
        config.cwd = child_cwd;
        config.workspace_roots = vec![worktree.clone()];
        permissions.set_workspace_roots(config.workspace_roots.clone());
    }
    if let Some(snapshot) = &mut settings.options.environments {
        for state in &mut snapshot.environments {
            let TurnEnvironmentState::Ready(environment) = state else {
                return Err(HostError::Unsupported(
                    "workflow requires ready environments for restricted agents".into(),
                ));
            };
            let selection = &mut environment.selection;
            if isolated {
                selection.cwd = PathUri::from_abs_path(&config.cwd);
                selection.workspace_roots = vec![PathUri::from_abs_path(&worktree)];
            }
            if let EnvironmentConfigState::Ready(environment_config) = &mut selection.config {
                environment_config.permission_profile =
                    permissions.permission_profile_state().snapshot();
                if isolated {
                    environment_config.workspace_roots = selection.workspace_roots.clone();
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
