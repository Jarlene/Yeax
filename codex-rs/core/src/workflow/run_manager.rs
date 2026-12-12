//! Lifecycle orchestrator for background workflow runs.
//!
//! The manager owns run records, the active-run budget, pause/resume/stop
//! intent, and terminal persistence. Engine execution and agent spawning stay
//! behind [`WorkflowRunRunner`] so this module has no dependency on
//! `AgentControl`, `CodexThread`, or tool invocation state.

// The lifecycle manager intentionally exposes the full resume/save/snapshot
// surface required by TASK-030; the current product path calls a subset and the
// remainder is exercised by `run_manager_tests`. Deviation D-12 records this.
#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use codex_workflow::run::{PauseKind, WorkflowOutcome};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::manager::TaskNames;
use super::manager::WorkflowControlError;
use super::manager::WorkflowLimits;
use super::paths::WorkflowPaths;
use super::registry;
use super::registry::ResolvedWorkflow;
use super::registry::WorkflowOrigin;
use super::registry::WorkflowRegistry;
use super::request_service::ControlAction;
use super::request_service::RunScriptLookup;
use super::store::RunState;
use super::store::Store;
use super::tracker::AgentPhase;
use super::tracker::PauseReason;
use super::tracker::RunStatus;
use super::tracker::Tracker;
use super::tracker::WorkflowSnapshot;

/// Inputs already resolved and validated by `RequestService`.
pub(crate) struct LaunchRequest {
    pub enabled: bool,
    pub name: String,
    pub objective: String,
    pub script: String,
    pub script_path: Option<PathBuf>,
    pub args: Value,
    pub effort: Option<String>,
    pub agent_budget: Option<u64>,
    pub phases: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct LaunchOutcome {
    pub run_id: String,
    pub task_id: String,
    pub name: String,
    pub display_name: String,
    pub script_path: String,
    pub message: String,
}

/// Read-only run view shared with app-server (`TASK-033`) and the TUI.
///
/// Field order is fixed so the protocol DTO can map it one-to-one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowRunSummary {
    pub run_id: String,
    pub name: String,
    pub status: String,
    pub phase: Option<String>,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    pub agent_count: u32,
    pub script_path: PathBuf,
    pub run_dir: PathBuf,
    pub degraded_fields: Vec<String>,
}

/// Everything a runner needs to execute one script. The runner owns host I/O.
#[derive(Clone)]
pub(crate) struct RunContext {
    pub run_id: String,
    pub name: String,
    pub script: String,
    pub args: Value,
    pub effort: Option<String>,
    pub agent_budget: Option<u64>,
    pub paths: Arc<WorkflowPaths>,
    pub max_concurrent_agents: u16,
    pub script_path: PathBuf,
    pub args_path: PathBuf,
    pub effort_path: PathBuf,
    pub scratch_dir: PathBuf,
    pub cancel: CancellationToken,
    pub tracker: Arc<Mutex<Tracker>>,
    pub execution_epoch: u64,
    pub allow_fork_context: bool,
    pub previous_failure: Option<String>,
}

pub(crate) type RunFuture = Pin<Box<dyn Future<Output = WorkflowOutcome> + Send + 'static>>;

/// Executes the engine plus host service. Injected so lifecycle tests do not
/// need a model, a runtime, or the filesystem beyond the run record itself.
pub(crate) trait WorkflowRunRunner: Send + Sync {
    fn start(&self, context: RunContext) -> RunFuture;
}

struct RunHandle {
    run_id: String,
    display_name: String,
    script_path: PathBuf,
    args: Value,
    cancel: Mutex<CancellationToken>,
    execution: tokio::sync::Mutex<()>,
    tracker: Arc<Mutex<Tracker>>,
    names: Mutex<TaskNames>,
    execution_epoch: AtomicU64,
}

impl RunHandle {
    fn snapshot(&self) -> WorkflowSnapshot {
        lock(&self.tracker).snapshot()
    }

    fn status(&self) -> RunStatus {
        lock(&self.tracker).status()
    }
}

#[path = "restore.rs"]
mod restore;

pub struct WorkflowManager {
    admission: Mutex<()>,
    paths: Arc<WorkflowPaths>,
    store: Store,
    runner: Arc<dyn WorkflowRunRunner>,
    limits: WorkflowLimits,
    runs: Mutex<HashMap<String, Arc<RunHandle>>>,
    events: broadcast::Sender<WorkflowSnapshot>,
    next_seq: AtomicU64,
}

impl WorkflowManager {
    pub(crate) fn new(paths: Arc<WorkflowPaths>, runner: Arc<dyn WorkflowRunRunner>) -> Self {
        Self::with_limits(paths, runner, WorkflowLimits::default())
    }

    /// Build a manager whose capacity and budgets come from `[workflow]`.
    pub(crate) fn with_limits(
        paths: Arc<WorkflowPaths>,
        runner: Arc<dyn WorkflowRunRunner>,
        limits: WorkflowLimits,
    ) -> Self {
        let store = Store::new(paths.session_root().to_path_buf());
        let (events, _) = broadcast::channel(64);
        let manager = Self {
            admission: Mutex::new(()),
            paths,
            store,
            runner,
            limits,
            runs: Mutex::new(HashMap::new()),
            events,
            next_seq: AtomicU64::new(0),
        };
        manager.restore();
        manager
    }

    pub(crate) fn limits(&self) -> WorkflowLimits {
        self.limits
    }

    pub(crate) fn paths(&self) -> &Arc<WorkflowPaths> {
        &self.paths
    }

    /// Four-scope registry rooted at the same paths as the manager.
    pub(crate) fn registry(&self) -> Result<WorkflowRegistry, WorkflowControlError> {
        WorkflowRegistry::new(Arc::clone(&self.paths))
            .map_err(|error| WorkflowControlError::Unavailable(error.to_string()))
    }

    /// Launch the result of `RequestService::prepare`, so the tool handler has a
    /// single owner of registry resolution and feature gating.
    pub(crate) fn launch_prepared(
        &self,
        workflow: ResolvedWorkflow,
        args: Value,
        agent_budget: Option<u64>,
        effort: Option<String>,
        enabled: bool,
    ) -> Result<LaunchOutcome, WorkflowControlError> {
        let name = workflow.meta.name.clone();
        if let Some(scope) = workflow.scope {
            tracing::debug!(
                workflow = %name,
                scope = scope.label(),
                "launching resolved workflow"
            );
        }
        let objective = args
            .get("objective")
            .or_else(|| args.get("query"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| workflow.meta.description.clone());
        let phases = workflow
            .meta
            .phases
            .iter()
            .map(|phase| phase.title.clone())
            .collect();
        let script_path = match &workflow.origin {
            WorkflowOrigin::File(path) => Some(path.clone()),
            WorkflowOrigin::Builtin | WorkflowOrigin::Inline => None,
        };
        self.launch(LaunchRequest {
            enabled,
            name,
            objective,
            script: workflow.script,
            script_path,
            args,
            effort,
            agent_budget,
            phases,
        })
    }

    /// Pause or stop a run resolved by `RequestService`.
    pub(crate) fn control(
        &self,
        action: ControlAction,
        run_id: &str,
    ) -> Result<WorkflowSnapshot, WorkflowControlError> {
        match action {
            ControlAction::Pause => self.pause(run_id, PauseKind::User, "paused by user"),
            ControlAction::Stop => self.stop(run_id),
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<WorkflowSnapshot> {
        self.events.subscribe()
    }

    pub(crate) fn disconnect(&self) {
        let handles: Vec<_> = lock(&self.runs).values().cloned().collect();
        for handle in handles {
            if handle.status() == RunStatus::Active {
                lock(&handle.cancel).cancel();
            }
        }
    }

    pub(crate) fn active_count(&self) -> usize {
        // "Active" is the literal `active` status from design 03 section 4.5;
        // paused and budget-limited runs keep their records but no longer
        // consume one of the four launch slots.
        lock(&self.runs)
            .values()
            .filter(|handle| handle.status() == RunStatus::Active)
            .count()
    }

    /// Design 03 section 5.2: reject before creating any run record.
    pub(crate) fn launch(
        &self,
        request: LaunchRequest,
    ) -> Result<LaunchOutcome, WorkflowControlError> {
        if !request.enabled {
            return Err(WorkflowControlError::Disabled);
        }
        let _admission = lock(&self.admission);
        let active = self.active_count();
        if active >= self.limits.max_active_runs {
            return Err(WorkflowControlError::MaxActiveRunsExceeded {
                active,
                max: self.limits.max_active_runs,
            });
        }
        let agent_budget = request
            .agent_budget
            .or(Some(self.limits.default_agent_budget));
        let run_id = self.next_run_id();
        let args_json = serde_json::to_string(&request.args)
            .map_err(|error| WorkflowControlError::LaunchFailed(error.to_string()))?;
        let now = now_ms();
        let layout = self
            .store
            .create_run(
                &run_id,
                &request.name,
                &request.objective,
                &request.script,
                &args_json,
                request.effort.as_deref(),
                now,
            )
            .map_err(|error| WorkflowControlError::LaunchFailed(error.to_string()))?;
        let display_name = self
            .store
            .load_manifest()
            .ok()
            .and_then(|load| {
                load.manifest
                    .runs
                    .iter()
                    .find(|entry| entry.run_id == run_id)
                    .map(|entry| entry.display_name.clone())
            })
            .unwrap_or_else(|| request.name.clone());
        let tracker = Arc::new(Mutex::new(Tracker::new(
            run_id.clone(),
            display_name.clone(),
            request.objective.clone(),
            request.phases.clone(),
            agent_budget,
            true,
            now,
        )));
        let cancel = CancellationToken::new();
        let handle = Arc::new(RunHandle {
            run_id: run_id.clone(),
            display_name: display_name.clone(),
            script_path: layout.script_path(),
            args: request.args.clone(),
            cancel: Mutex::new(cancel.clone()),
            execution: tokio::sync::Mutex::new(()),
            tracker: Arc::clone(&tracker),
            names: Mutex::new(TaskNames::default()),
            execution_epoch: AtomicU64::new(1),
        });
        lock(&self.runs).insert(run_id.clone(), Arc::clone(&handle));
        self.persist_state(&handle, now);

        let context = RunContext {
            run_id: run_id.clone(),
            name: request.name.clone(),
            allow_fork_context: builtin_script(&request.script),
            script: request.script,
            args: request.args,
            effort: request.effort,
            agent_budget,
            paths: Arc::clone(&self.paths),
            max_concurrent_agents: self.limits.max_concurrent_agents,
            script_path: handle.script_path.clone(),
            args_path: layout.args_path(),
            effort_path: layout.effort_path(),
            scratch_dir: layout.scratch_dir(),
            cancel,
            tracker,
            execution_epoch: 1,
            previous_failure: None,
        };
        self.execute(handle, context);
        let script_path = request
            .script_path
            .unwrap_or_else(|| layout.script_path())
            .display()
            .to_string();
        Ok(LaunchOutcome {
            task_id: run_id.clone(),
            run_id,
            name: request.name,
            display_name,
            script_path,
            message: "workflow launched".to_string(),
        })
    }

    fn execute(&self, handle: Arc<RunHandle>, context: RunContext) {
        let runner = Arc::clone(&self.runner);
        let store = self.store.clone();
        let events = self.events.clone();
        tokio::spawn(async move {
            // A new epoch must not replay the journal until its predecessor has drained.
            let _execution = handle.execution.lock().await;
            let epoch = context.execution_epoch;
            if context.cancel.is_cancelled() {
                return;
            }
            let mut work = runner.start(context);
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
            let mut revision = None;
            let outcome = loop {
                tokio::select! {
                    outcome = &mut work => break outcome,
                    _ = interval.tick() => {
                        let snapshot = handle.snapshot();
                        if snapshot.status == RunStatus::Active && revision != Some(snapshot.revision) {
                            revision = Some(snapshot.revision);
                            let _ = events.send(snapshot);
                        }
                    }
                }
            };
            let _control = lock(&handle.cancel);
            if epoch == handle.execution_epoch.load(Ordering::SeqCst)
                && handle.status() == RunStatus::Active
            {
                finish_run(store, Arc::clone(&handle), outcome, events);
            }
        });
    }

    pub(crate) fn pause(
        &self,
        run_id: &str,
        kind: PauseKind,
        message: &str,
    ) -> Result<WorkflowSnapshot, WorkflowControlError> {
        let handle = self.handle(run_id)?;
        let cancel = lock(&handle.cancel);
        let reason = pause_reason(kind);
        {
            let mut tracker = lock(&handle.tracker);
            tracker
                .pause(reason, message)
                .map_err(|_| WorkflowControlError::NotApplicable {
                    run_id: run_id.to_string(),
                    status: tracker.status(),
                    allowed: vec!["resume", "stop"],
                })?;
        }
        cancel.cancel();
        self.persist_state(&handle, now_ms());
        Ok(handle.snapshot())
    }

    pub(crate) fn resume(
        &self,
        run_id: &str,
        agent_budget: Option<u64>,
    ) -> Result<WorkflowSnapshot, WorkflowControlError> {
        let handle = self.handle(run_id)?;
        let _admission = lock(&self.admission);
        let mut cancel = lock(&handle.cancel);
        if agent_budget
            .is_some_and(|budget| budget == 0 || budget > codex_workflow::MAX_AGENT_BUDGET)
        {
            return Err(WorkflowControlError::LaunchFailed(
                "invalid workflow budget".into(),
            ));
        }
        let active = self.active_count();
        if handle.status().can_resume() && active >= self.limits.max_active_runs {
            return Err(WorkflowControlError::MaxActiveRunsExceeded {
                active,
                max: self.limits.max_active_runs,
            });
        }
        let previous = handle.snapshot();
        let layout = self
            .store
            .run_layout(&handle.run_id)
            .map_err(|e| WorkflowControlError::LaunchFailed(e.to_string()))?;
        let script = registry::read_trusted_source(&handle.script_path)
            .map_err(|e| WorkflowControlError::LaunchFailed(e.to_string()))?;
        let effort = registry::read_trusted_source(&layout.effort_path())
            .ok()
            .filter(|v| !v.is_empty());
        {
            let mut tracker = lock(&handle.tracker);
            tracker
                .resume(agent_budget)
                .map_err(|_| WorkflowControlError::NotApplicable {
                    run_id: run_id.to_string(),
                    status: tracker.status(),
                    allowed: vec!["resume", "stop"],
                })?;
        }
        *cancel = CancellationToken::new();
        let execution_epoch = handle.execution_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.execute(
            Arc::clone(&handle),
            RunContext {
                run_id: handle.run_id.clone(),
                name: previous.name,
                allow_fork_context: builtin_script(&script),
                script,
                args: handle.args.clone(),
                effort,
                agent_budget: handle.snapshot().budget.total,
                paths: Arc::clone(&self.paths),
                max_concurrent_agents: self.limits.max_concurrent_agents,
                script_path: handle.script_path.clone(),
                args_path: layout.args_path(),
                effort_path: layout.effort_path(),
                scratch_dir: layout.scratch_dir(),
                cancel: cancel.clone(),
                tracker: Arc::clone(&handle.tracker),
                execution_epoch,
                previous_failure: previous.result_summary,
            },
        );
        self.persist_state(&handle, now_ms());
        Ok(handle.snapshot())
    }

    /// Fixed stop order: cancel scheduling first, then report the terminal state.
    pub(crate) fn stop(&self, run_id: &str) -> Result<WorkflowSnapshot, WorkflowControlError> {
        let handle = self.handle(run_id)?;
        let cancel = lock(&handle.cancel);
        {
            let mut tracker = lock(&handle.tracker);
            tracker
                .stop()
                .map_err(|_| WorkflowControlError::NotApplicable {
                    run_id: run_id.to_string(),
                    status: tracker.status(),
                    allowed: vec!["stop"],
                })?;
        }
        cancel.cancel();
        self.persist_state(&handle, now_ms());
        Ok(handle.snapshot())
    }

    pub(crate) fn snapshot(&self, run_id: &str) -> Result<WorkflowSnapshot, WorkflowControlError> {
        Ok(self.handle(run_id)?.snapshot())
    }

    /// app-server-facing pause; the user-initiated reason is fixed here.
    pub fn pause_run(&self, run_id: &str) -> Result<WorkflowRunSummary, WorkflowControlError> {
        let selected = self.select_run(run_id, RunStatus::can_pause)?;
        self.pause(&selected, PauseKind::User, "paused by user")?;
        self.run_summary(&selected)
            .ok_or_else(|| WorkflowControlError::RunNotFound(run_id.to_string()))
    }

    pub fn resume_run(
        &self,
        run_id: &str,
        budget: Option<u32>,
    ) -> Result<WorkflowRunSummary, WorkflowControlError> {
        let selected = self.select_run(run_id, RunStatus::can_resume)?;
        self.resume(&selected, budget.map(u64::from))?;
        self.run_summary(&selected)
            .ok_or_else(|| WorkflowControlError::RunNotFound(run_id.to_string()))
    }

    pub fn stop_run(&self, run_id: &str) -> Result<WorkflowRunSummary, WorkflowControlError> {
        let selected = self.select_run(run_id, RunStatus::can_stop)?;
        self.stop(&selected)?;
        self.run_summary(&selected)
            .ok_or_else(|| WorkflowControlError::RunNotFound(run_id.to_string()))
    }

    pub(crate) fn list(&self) -> Vec<WorkflowSnapshot> {
        let handles: Vec<Arc<RunHandle>> = lock(&self.runs).values().cloned().collect();
        let mut snapshots: Vec<WorkflowSnapshot> =
            handles.iter().map(|handle| handle.snapshot()).collect();
        snapshots.sort_by(|left, right| left.run_id.cmp(&right.run_id));
        snapshots
    }

    /// App-server read view. Completed runs are included only on request.
    pub fn workflow_names(&self) -> Result<Vec<String>, WorkflowControlError> {
        Ok(self
            .registry()?
            .list()
            .into_iter()
            .filter(|item| item.shadowed_by.is_none())
            .map(|item| item.name)
            .collect())
    }

    pub fn run_events(
        &self,
        id: codex_protocol::ThreadId,
        include_completed: bool,
    ) -> Vec<codex_protocol::workflow::WorkflowUpdatedEvent> {
        self.list()
            .iter()
            .filter(|s| include_completed || !s.status.is_terminal())
            .map(|s| super::notify::snapshot_to_event(id, s, now_ms()))
            .collect()
    }

    pub fn list_runs(&self, include_completed: bool) -> Vec<WorkflowRunSummary> {
        let mut handles: Vec<Arc<RunHandle>> = lock(&self.runs).values().cloned().collect();
        handles.sort_by(|left, right| left.run_id.cmp(&right.run_id));
        handles
            .into_iter()
            .filter(|handle| include_completed || !handle.status().is_terminal())
            .map(|handle| self.summary_for(&handle))
            .collect()
    }

    pub fn run_summary(&self, run_id: &str) -> Option<WorkflowRunSummary> {
        let handle = self.handle(run_id).ok()?;
        Some(self.summary_for(&handle))
    }

    pub fn script_path(&self, run_id: &str) -> Option<PathBuf> {
        let id = self
            .find_run_id(run_id)
            .unwrap_or_else(|| run_id.to_string());
        lock(&self.runs)
            .get(&id)
            .map(|handle| handle.script_path.clone())
    }

    pub fn run_dir(&self, run_id: &str) -> Option<PathBuf> {
        self.paths.run_dir(run_id).ok()
    }

    pub(crate) fn resumable(&self) -> Vec<String> {
        let mut run_ids: Vec<String> = lock(&self.runs)
            .values()
            .filter(|handle| handle.status().can_resume())
            .map(|handle| handle.run_id.clone())
            .collect();
        run_ids.sort();
        run_ids
    }

    /// Publish the frozen source into the trusted project, without replacing existing files.
    pub fn save_project_workflow(
        &self,
        run_id: &str,
        name: &str,
    ) -> Result<PathBuf, WorkflowControlError> {
        let handle = self.handle(run_id)?;
        let script = registry::read_trusted_source(&handle.script_path).map_err(|error| {
            WorkflowControlError::SaveFailed {
                path: handle.script_path.clone(),
                detail: error.to_string(),
            }
        })?;
        let meta = codex_workflow::extract_meta(&script)
            .map_err(|error| WorkflowControlError::LaunchFailed(error.to_string()))?;
        if meta.name != handle.display_name || (name != run_id && name != meta.name) {
            return Err(WorkflowControlError::InvalidName(format!(
                "Save requires the original workflow name '{}'",
                meta.name
            )));
        }
        if super::assets::builtin_scripts()
            .iter()
            .any(|asset| asset.name == meta.name)
        {
            return Err(WorkflowControlError::InvalidName(format!(
                "'{}' is already built in",
                meta.name
            )));
        }
        registry::save_project_workflow(&self.paths, &meta.name, &script).map_err(|error| {
            match error {
                registry::RegistryError::SaveExists { path } => {
                    WorkflowControlError::SaveExists(path)
                }
                registry::RegistryError::InvalidName(name) => {
                    WorkflowControlError::InvalidName(name)
                }
                other => WorkflowControlError::SaveFailed {
                    path: self
                        .paths
                        .project_dir()
                        .unwrap_or_else(|| self.paths.user_dir())
                        .to_path_buf(),
                    detail: other.to_string(),
                },
            }
        })
    }

    fn summary_for(&self, handle: &RunHandle) -> WorkflowRunSummary {
        let snapshot = handle.snapshot();
        let started_at_ms = lock(&handle.tracker).started_at_ms();
        WorkflowRunSummary {
            run_id: snapshot.run_id,
            name: snapshot.name,
            status: snapshot.status.as_str().to_string(),
            phase: snapshot.current_phase,
            started_at_ms: i64::try_from(started_at_ms).unwrap_or(i64::MAX),
            updated_at_ms: i64::try_from(started_at_ms.saturating_add(snapshot.elapsed_ms))
                .unwrap_or(i64::MAX),
            agent_count: u32::try_from(snapshot.agents.len()).unwrap_or(u32::MAX),
            script_path: handle.script_path.clone(),
            run_dir: self
                .paths
                .run_dir(&handle.run_id)
                .unwrap_or_else(|_| handle.script_path.with_extension("")),
            degraded_fields: snapshot.degraded_fields,
        }
    }

    /// Exposed for the host service: next deterministic task name in a run.
    pub(crate) fn task_name(
        &self,
        run_id: &str,
        source: &str,
    ) -> Result<String, WorkflowControlError> {
        let handle = self.handle(run_id)?;
        Ok(lock(&handle.names).next(source))
    }

    fn select_run(
        &self,
        key: &str,
        applicable: impl Fn(RunStatus) -> bool,
    ) -> Result<String, WorkflowControlError> {
        let runs = lock(&self.runs);
        if key.is_empty() {
            return Err(WorkflowControlError::RunNotFound(key.into()));
        }
        if runs.contains_key(key) {
            return Ok(key.to_owned());
        }
        if let Some(exact) = runs.values().find(|h| h.display_name == key) {
            return Ok(exact.run_id.clone());
        }
        let mut matches = runs
            .values()
            .filter(|h| h.run_id.starts_with(key) || h.display_name.starts_with(key))
            .collect::<Vec<_>>();
        if matches.len() > 1 {
            let applicable_runs = matches
                .iter()
                .copied()
                .filter(|h| applicable(h.status()))
                .collect::<Vec<_>>();
            if applicable_runs.len() == 1 {
                matches = applicable_runs;
            }
        }
        match matches.as_slice() {
            [] => Err(WorkflowControlError::RunNotFound(key.into())),
            [one] => Ok(one.run_id.clone()),
            _ => {
                let mut names = matches
                    .iter()
                    .map(|h| h.display_name.as_str())
                    .collect::<Vec<_>>();
                names.sort_unstable();
                Err(WorkflowControlError::LaunchFailed(format!(
                    "Ambiguous workflow '{key}'. Choose one of {}",
                    names.join(", ")
                )))
            }
        }
    }

    fn handle(&self, run_id: &str) -> Result<Arc<RunHandle>, WorkflowControlError> {
        let id = self
            .find_run_id(run_id)
            .ok_or_else(|| WorkflowControlError::RunNotFound(run_id.to_string()))?;
        lock(&self.runs)
            .get(&id)
            .cloned()
            .ok_or_else(|| WorkflowControlError::RunNotFound(run_id.to_string()))
    }

    fn persist_state(&self, handle: &RunHandle, now_ms: u64) {
        let snapshot = handle.snapshot();
        let state = RunState {
            status: snapshot.status,
            revision: snapshot.revision,
            current_phase: snapshot.current_phase.clone(),
            phases: snapshot.phases.clone(),
            agents_used: snapshot
                .budget
                .spent
                .saturating_add(snapshot.budget.reserved),
            agent_budget: snapshot.budget.total,
            result_summary: snapshot.result_summary.clone(),
            agents: snapshot.agents.clone(),
            updated_at_ms: now_ms,
        };
        let _ = self.store.write_state(&handle.run_id, &state);
        let _ = self
            .store
            .update_manifest_status(&handle.run_id, snapshot.status, now_ms);
        let _ = self.events.send(snapshot);
    }

    fn next_run_id(&self) -> String {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        format!("wf_{:012x}", nanos.wrapping_add(seq))
    }
}

fn builtin_script(script: &str) -> bool {
    super::assets::builtin_scripts()
        .iter()
        .any(|asset| asset.content == script)
}

fn finish_run(
    store: Store,
    handle: Arc<RunHandle>,
    outcome: WorkflowOutcome,
    events: broadcast::Sender<WorkflowSnapshot>,
) {
    let now = now_ms();
    {
        let mut tracker = lock(&handle.tracker);
        match outcome {
            WorkflowOutcome::Completed { result } => {
                let summary = summarize(&result);
                if let Ok(layout) = store.run_layout(&handle.run_id)
                    && let Ok(bytes) = serde_json::to_vec_pretty(&result)
                    && let Err(error) = super::persist::atomic_write(
                        &layout.root().join("result.json"),
                        &bytes,
                        16 * 1024 * 1024,
                    )
                {
                    tracing::warn!(%error,"could not save workflow result");
                    tracker.note_degraded("result.json");
                }
                let _ = tracker.complete(summary);
            }
            WorkflowOutcome::Paused { kind, message } => {
                let _ = tracker.pause(pause_reason(kind), message);
            }
            WorkflowOutcome::BudgetExceeded { message } => {
                let _ = tracker.budget_limited(Some(message));
            }
            WorkflowOutcome::Cancelled => {
                if !tracker.status().is_terminal() {
                    let _ = tracker.stop();
                }
            }
            WorkflowOutcome::Failed { error } => {
                let _ = tracker.fail(Some(error));
            }
        }
    }
    // Terminal state is persisted before broadcast (design 02 section 4.5).
    let snapshot = handle.snapshot();
    let state = RunState {
        status: snapshot.status,
        revision: snapshot.revision,
        current_phase: snapshot.current_phase.clone(),
        phases: snapshot.phases.clone(),
        agents_used: snapshot
            .budget
            .spent
            .saturating_add(snapshot.budget.reserved),
        agent_budget: snapshot.budget.total,
        result_summary: snapshot.result_summary.clone(),
        agents: snapshot.agents.clone(),
        updated_at_ms: now,
    };
    let _ = store.write_state(&handle.run_id, &state);
    let _ = store.update_manifest_status(&handle.run_id, snapshot.status, now);
    let _ = events.send(snapshot);
}

fn summarize(result: &Value) -> Option<String> {
    if result.is_null() {
        return None;
    }
    let text = result
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| result.to_string());
    Some(text[..text.floor_char_boundary(super::tracker::MAX_EVENT_MESSAGE_BYTES)].to_string())
}

fn pause_reason(kind: PauseKind) -> PauseReason {
    match kind {
        PauseKind::User => PauseReason::User,
        PauseKind::BackOff => PauseReason::BackOff,
        PauseKind::NoProgress => PauseReason::NoProgress,
        PauseKind::Verification => PauseReason::Verification,
        PauseKind::Infra => PauseReason::Infra,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks an agent row terminal when the runner observes its final status.
pub(crate) fn finish_agent(
    tracker: &Mutex<Tracker>,
    agent_id: &str,
    phase: AgentPhase,
    tokens_used: u64,
) {
    lock(tracker).agent_finished(agent_id, phase, tokens_used, now_ms());
}

/// The manager is also the read-only run view used by `RequestService` to
/// resolve `resume`, and the "sole active run" shorthand for pause/stop.
impl RunScriptLookup for WorkflowManager {
    fn find_run_id(&self, key: &str) -> Option<String> {
        self.select_run(key, |_| true).ok()
    }

    fn script_copy_for(&self, run_id: &str) -> Option<String> {
        let dir = self.paths.run_dir(run_id).ok()?;
        registry::read_trusted_source(&dir.join("script.rhai")).ok()
    }

    fn args_copy_for(&self, run_id: &str) -> Option<Value> {
        let dir = self.paths.run_dir(run_id).ok()?;
        let text = registry::read_trusted_source(&dir.join("args.json")).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn active_run_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = lock(&self.runs)
            .values()
            .filter(|handle| !handle.status().is_terminal())
            .map(|handle| handle.run_id.clone())
            .collect();
        ids.sort();
        ids
    }
}

#[cfg(test)]
#[path = "run_manager_tests.rs"]
mod tests;
