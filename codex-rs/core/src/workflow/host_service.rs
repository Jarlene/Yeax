//! Host side of the engine protocol (design 02 sections 4.1-4.3, TASK-028).
//!
//! The engine sends every host interaction through the 12-variant
//! [`WorkflowHostRequest`] channel. This service owns the run-scoped answers:
//! budget leases, phase/log/telemetry bookkeeping, scratch files, template
//! rendering, registry lookups, and git diffs. Agent spawning and interruption
//! stay behind [`AgentSpawner`] so this module is testable without a model or a
//! live child agent.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;

use codex_workflow::MAX_AGENT_BUDGET;
use codex_workflow::host::AgentOpts;
use codex_workflow::host::AgentResult;
use codex_workflow::host::BudgetState;
use codex_workflow::host::HostError;
use codex_workflow::host::WorkflowHostRequest;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::assets;
use super::registry::WorkflowRegistry;
use super::store::Store;
use super::tracker::Tracker;

/// One child-agent spawn as seen by the host.
#[derive(Debug, Clone)]
pub(crate) struct SpawnRequest {
    pub run_id: String,
    pub phase: Option<String>,
    pub opts: AgentOpts,
    pub tracker: Arc<Mutex<Tracker>>,
}

pub(crate) type SpawnFuture =
    Pin<Box<dyn Future<Output = Result<AgentResult, HostError>> + Send + 'static>>;

/// The only piece of the host that needs `AgentControl` / `CodexThread`.
///
/// Keeping it behind a trait lets the host protocol be exercised with a fake
/// spawner; production uses [`super::runtime::Spawner`], which creates real
/// host children.
pub(crate) trait AgentSpawner: Send + Sync {
    fn resolve_workflow(&self, name: &str) -> Result<String, HostError>;
    fn spawn_agent(&self, request: SpawnRequest) -> SpawnFuture;
    fn git_diff_since<'a>(
        &'a self,
        commit: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<String, HostError>>;
}

// Keep Yeah's accepted aliases at the wire boundary. Tool selection and
// sandbox policy must both receive the same canonical spelling.
pub(crate) fn canonical_capability_mode(mode: &str) -> Option<&'static str> {
    match mode {
        "read-only" | "readonly" | "readOnly" | "read_only" | "ReadOnly" => Some("read-only"),
        "read-write" | "readwrite" | "readWrite" | "read_write" | "ReadWrite" => Some("read-write"),
        "execute" | "Execute" | "EXECUTE" => Some("execute"),
        "all" | "All" | "ALL" => Some("all"),
        _ => None,
    }
}

/// Read-write and execute grant disjoint capabilities beyond read-only.
/// An omitted mode imposes no extra restriction, but an invalid mode is an error.
pub(crate) fn intersect_capability_modes(
    requested: Option<&str>,
    ceiling: Option<&str>,
) -> Result<Option<String>, HostError> {
    let parse = |mode: &str| {
        canonical_capability_mode(mode)
            .ok_or_else(|| HostError::Unsupported("capability_mode".into()))
    };
    let requested = requested.map(parse).transpose()?;
    let ceiling = ceiling.map(parse).transpose()?;
    let mode = match (requested, ceiling) {
        (None, mode) | (mode, None) => mode,
        (Some("all"), mode) | (mode, Some("all")) => mode,
        (Some(a), Some(b)) if a == b => Some(a),
        _ => Some("read-only"),
    };
    Ok(mode.map(str::to_owned))
}

fn diff_text(bytes: &[u8]) -> String {
    const LIMIT: usize = 256 * 1024;
    let mut text = String::from_utf8_lossy(bytes).into_owned();
    if text.len() > LIMIT {
        text.truncate(text.floor_char_boundary(LIMIT));
        text.push_str("\n… [diff truncated]");
    }
    text
}

/// Default in-tree implementation for the non-agent host verbs.
pub(crate) async fn git_diff_since(
    cwd: &std::path::Path,
    commit: &str,
) -> Result<String, HostError> {
    if commit.is_empty() || !commit.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return Err(HostError::Failed(
            "git_diff_since expects a commit hash".to_string(),
        ));
    }
    let output = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new("git")
            .kill_on_drop(true)
            .arg("-C")
            .arg(cwd)
            .arg("diff")
            .arg("--no-ext-diff")
            .arg("--no-textconv")
            .arg(commit)
            .output(),
    )
    .await
    .map_err(|_| HostError::Failed("git diff timed out after 20s".into()))?
    .map_err(|error| HostError::Failed(format!("git diff: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(HostError::Failed(format!(
            "git diff {commit} failed: {}",
            stderr.trim()
        )));
    }
    Ok(diff_text(&output.stdout))
}

pub(crate) struct WorkflowHostService {
    run_id: String,
    tracker: Arc<Mutex<Tracker>>,
    store: Store,
    _registry: Arc<WorkflowRegistry>,
    spawner: Arc<dyn AgentSpawner>,
    cancel: CancellationToken,
    max_agent_calls: u64,
    admitted_agent_calls: Arc<Mutex<u64>>,
    spawn_slots: Arc<Semaphore>,
}

impl WorkflowHostService {
    pub(crate) fn new(
        run_id: String,
        tracker: Arc<Mutex<Tracker>>,
        store: Store,
        registry: Arc<WorkflowRegistry>,
        spawner: Arc<dyn AgentSpawner>,
        cancel: CancellationToken,
        max_concurrent_agents: u16,
    ) -> Self {
        Self {
            run_id,
            tracker,
            store,
            _registry: registry,
            spawner,
            cancel,
            max_agent_calls: MAX_AGENT_BUDGET * 2,
            admitted_agent_calls: Arc::new(Mutex::new(0)),
            spawn_slots: Arc::new(Semaphore::new(usize::from(max_concurrent_agents.max(1)))),
        }
    }

    /// Drain the host channel until the engine drops the sender.
    pub(crate) async fn serve(&self, mut rx: mpsc::UnboundedReceiver<WorkflowHostRequest>) {
        while let Some(request) = rx.recv().await {
            self.dispatch(request);
        }
    }

    pub(crate) fn dispatch(&self, request: WorkflowHostRequest) {
        match request {
            WorkflowHostRequest::ReserveAgentCalls { count, reply } => {
                let result = self.reserve_calls(count);
                let _ = reply.send(result);
            }
            WorkflowHostRequest::ReleaseAgentCalls { count, reply } => {
                let mut admitted = lock(&self.admitted_agent_calls);
                let mut tracker = lock(&self.tracker);
                let previous = tracker.clone();
                tracker.release_agents(count);
                let result = self.checkpoint(&tracker);
                if result.is_err() {
                    *tracker = previous;
                } else {
                    *admitted = admitted.saturating_sub(count);
                }
                let _ = reply.send(result);
            }
            WorkflowHostRequest::SpawnAgent { mut opts, reply } => {
                if self.cancel.is_cancelled() {
                    let _ = reply.send(Err(HostError::Cancelled));
                    return;
                }
                if opts.prompt.len() > 1024 * 1024
                    || opts
                        .label
                        .iter()
                        .chain(opts.phase.iter())
                        .any(|s| s.len() > 256)
                {
                    let _ = reply.send(Err(HostError::Failed(
                        "workflow agent prompt exceeds 1 MiB or label/phase exceeds 256 bytes"
                            .into(),
                    )));
                    return;
                }
                if let Some(mode) = opts.capability_mode.as_deref() {
                    let Some(canonical) = canonical_capability_mode(mode) else {
                        let _ = reply.send(Err(HostError::Unsupported("capability_mode".into())));
                        return;
                    };
                    opts.capability_mode = Some(canonical.into());
                }
                let spawner = Arc::clone(&self.spawner);
                let slots = Arc::clone(&self.spawn_slots);
                let cancel = self.cancel.clone();
                let phase = opts.phase.clone();
                let run_id = self.run_id.clone();
                let tracker = Arc::clone(&self.tracker);
                tokio::spawn(async move {
                    let permit = match slots.acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => {
                            let _ = reply.send(Err(HostError::Failed(
                                "workflow spawn gate closed".to_string(),
                            )));
                            return;
                        }
                    };
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(HostError::Cancelled),
                        result = spawner.spawn_agent(SpawnRequest {
                            run_id,
                            phase: phase.or_else(||lock(&tracker).snapshot().current_phase),
                            tracker,
                            opts,
                        }) => result,
                    };
                    drop(permit);
                    let _ = reply.send(result);
                });
            }
            WorkflowHostRequest::ResolveWorkflow { name, reply } => {
                let result = self.spawner.resolve_workflow(&name);
                let _ = reply.send(result);
            }
            WorkflowHostRequest::Log { replayed: true, .. }
            | WorkflowHostRequest::Telemetry { replayed: true, .. }
            | WorkflowHostRequest::Phase { replayed: true, .. } => {}
            WorkflowHostRequest::Phase { title, .. } => {
                if title.len() <= 256 {
                    let _ = lock(&self.tracker).set_phase(title);
                }
            }
            WorkflowHostRequest::Log { message, .. } => {
                let _ = lock(&self.tracker).push_event("log", message, None);
            }
            WorkflowHostRequest::Telemetry { name, fields, .. } => {
                let _ = lock(&self.tracker).push_event(
                    "telemetry",
                    name,
                    Some(format!(
                        "{} fields",
                        fields.as_object().map_or(0, |f| f.len())
                    )),
                );
            }
            WorkflowHostRequest::BudgetQuery { reply } => {
                let snapshot = lock(&self.tracker).snapshot();
                let budget = snapshot.budget;
                let _ = reply.send(Ok(BudgetState {
                    total: budget.total,
                    spent: budget.spent,
                    reserved: budget.reserved,
                    remaining: budget.remaining,
                }));
            }
            WorkflowHostRequest::RenderTemplate { name, vars, reply } => {
                let result = assets::render_template(&name, &vars)
                    .map_err(|error| HostError::Failed(error.to_string()));
                let _ = reply.send(result);
            }
            WorkflowHostRequest::WriteScratchFile {
                name,
                content,
                reply,
            } => {
                let result = self
                    .store
                    .write_scratch(&self.run_id, &name, &content)
                    .map(|_| format!("scratch/{name}"))
                    .map_err(|error| HostError::Failed(error.to_string()));
                let _ = reply.send(result);
            }
            WorkflowHostRequest::ReadScratchFile { name, reply } => {
                let result = self
                    .store
                    .read_scratch(&self.run_id, &name)
                    .map_err(|error| HostError::Failed(error.to_string()));
                let _ = reply.send(result);
            }
            WorkflowHostRequest::GitDiffSince { commit, reply } => {
                let spawner = Arc::clone(&self.spawner);
                let cancel = self.cancel.clone();
                tokio::spawn(async move {
                    let result = tokio::select! {
                        _ = cancel.cancelled() => Err(HostError::Cancelled),
                        result = spawner.git_diff_since(&commit) => result,
                    };
                    let _ = reply.send(result);
                });
            }
        }
    }

    fn checkpoint(&self, tracker: &Tracker) -> Result<(), HostError> {
        let state = super::store::RunState::from_snapshot(&tracker.snapshot(), now_ms());
        self.store
            .write_state(&self.run_id, &state)
            .map_err(|error| {
                HostError::Failed(format!("could not persist workflow budget: {error}"))
            })
    }

    /// Per-run logical agent-run cap: `MAX_AGENT_BUDGET * (retries + 1)`.
    fn reserve_calls(&self, count: u64) -> Result<(), HostError> {
        let mut admitted = lock(&self.admitted_agent_calls);
        let requested = admitted.saturating_add(count);
        if requested > self.max_agent_calls {
            return Err(HostError::AgentCallQuotaExceeded {
                requested,
                maximum: self.max_agent_calls,
            });
        }
        let mut tracker = lock(&self.tracker);
        if tracker
            .snapshot()
            .budget
            .remaining
            .is_some_and(|remaining| count > remaining)
        {
            return Err(HostError::BudgetExceeded);
        }
        if self.cancel.is_cancelled() {
            return Err(HostError::Cancelled);
        }
        let previous = tracker.clone();
        tracker
            .reserve_agents(count)
            .map_err(|e| HostError::Failed(e.to_string()))?;
        if let Err(error) = self.checkpoint(&tracker) {
            *tracker = previous;
            return Err(error);
        }
        *admitted = requested;
        Ok(())
    }

    /// Exposed so the run watcher can finish a run whose host channel closed.
    #[allow(dead_code)]
    pub(crate) fn close_spawn_gate(&self) {
        self.spawn_slots.close();
    }

    #[allow(dead_code)]
    pub(crate) fn spawn_capacity(&self) -> usize {
        self.spawn_slots.available_permits()
    }

    #[allow(dead_code)]
    pub(crate) fn registry(&self) -> &Arc<WorkflowRegistry> {
        &self._registry
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Drain timeout for the stop sequence (design 02 §5.5).
pub(crate) const STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
#[path = "host_service_tests.rs"]
mod tests;
