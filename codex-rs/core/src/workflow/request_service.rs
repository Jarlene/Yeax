//! Parses and routes workflow tool requests. Launch/validate/control are kept
//! apart so a `pause`/`stop` can never accidentally create a run.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use codex_workflow::MAX_AGENT_BUDGET;
use codex_workflow::PhaseMeta;
use serde::Deserialize;
use serde_json::Value;

use super::WorkflowControlError;
use super::WorkflowManager;
use super::WorkflowRunSummary;
use super::assets::MAX_TEMPLATE_BYTES;
use super::paths::WorkflowPaths;
use super::registry::RegistryError;
use super::registry::ResolvedWorkflow;
use super::registry::WorkflowRegistry;
use super::registry::read_trusted_source;
use super::registry::resolve_by_path;
use super::registry::resolve_inline;
use super::registry::save_user_workflow;

pub(crate) const DEFAULT_AGENT_BUDGET: u64 = 128;
pub(crate) const MIN_AGENT_BUDGET: u64 = 1;
// P2 Grok import is explicit-only and not yet exposed; deviation D-16.
#[allow(dead_code)]
pub(crate) const MAX_GROK_IMPORT_BYTES: u64 = MAX_TEMPLATE_BYTES as u64;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum WorkflowSource {
    Name {
        name: String,
    },
    Script {
        script: String,
    },
    ScriptPath {
        script_path: String,
    },
    Resume {
        resume_from_run_id: String,
    },
    Pause {
        #[serde(default)]
        run_id: Option<String>,
    },
    Stop {
        #[serde(default)]
        run_id: Option<String>,
    },
}

impl WorkflowSource {
    pub(crate) fn is_control(&self) -> bool {
        matches!(self, Self::Pause { .. } | Self::Stop { .. })
    }

    pub(crate) fn is_resume(&self) -> bool {
        matches!(self, Self::Resume { .. })
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(try_from = "WireRequest")]
pub(crate) struct WorkflowRequest {
    pub source: WorkflowSource,
    pub agent_budget: Option<u64>,
    pub args: Option<Value>,
    pub validate_only: bool,
}

#[derive(Deserialize)]
struct WireRequest {
    source: Option<WorkflowSource>,
    agent_budget: Option<u64>,
    args: Option<Value>,
    #[serde(default)]
    validate_only: bool,
    name: Option<String>,
    script: Option<String>,
    script_path: Option<String>,
    resume_from_run_id: Option<String>,
}

impl TryFrom<WireRequest> for WorkflowRequest {
    type Error = &'static str;

    fn try_from(wire: WireRequest) -> Result<Self, Self::Error> {
        let nonblank = |text: &String| !text.trim().is_empty();
        let mut sources = [
            wire.source,
            wire.name
                .filter(nonblank)
                .map(|name| WorkflowSource::Name { name }),
            wire.script
                .filter(nonblank)
                .map(|script| WorkflowSource::Script { script }),
            wire.script_path
                .filter(nonblank)
                .map(|script_path| WorkflowSource::ScriptPath { script_path }),
            wire.resume_from_run_id
                .filter(nonblank)
                .map(|resume_from_run_id| WorkflowSource::Resume { resume_from_run_id }),
        ]
        .into_iter()
        .flatten();
        let mut source = sources.next().ok_or("missing workflow source")?;
        if sources.next().is_some() {
            return Err("workflow source fields are mutually exclusive");
        }
        match &mut source {
            WorkflowSource::Name { name: value }
            | WorkflowSource::ScriptPath { script_path: value }
            | WorkflowSource::Resume {
                resume_from_run_id: value,
            }
            | WorkflowSource::Pause {
                run_id: Some(value),
            }
            | WorkflowSource::Stop {
                run_id: Some(value),
            } => *value = value.trim().to_owned(),
            _ => {}
        }
        Ok(Self {
            source,
            agent_budget: wire.agent_budget,
            args: wire.args,
            validate_only: wire.validate_only,
        })
    }
}

impl WorkflowRequest {
    /// Parameter-level validation. Feature gating happens before this and is
    /// reported as `workflows_disabled`.
    pub(crate) fn validate(&self) -> Result<(), RequestError> {
        let value = match &self.source {
            WorkflowSource::Name { name } => Some(name),
            WorkflowSource::Script { script } => Some(script),
            WorkflowSource::ScriptPath { script_path } => Some(script_path),
            WorkflowSource::Resume { resume_from_run_id } => Some(resume_from_run_id),
            WorkflowSource::Pause { run_id } | WorkflowSource::Stop { run_id } => run_id.as_ref(),
        };
        if value.is_some_and(|text| text.trim().is_empty()) {
            return Err(RequestError::invalid_input(
                "workflow source value must not be blank",
            ));
        }
        if self.source.is_resume() && self.args.is_some() {
            return Err(RequestError::invalid_input("resume uses the original args"));
        }
        if let Some(budget) = self.agent_budget
            && !(MIN_AGENT_BUDGET..=MAX_AGENT_BUDGET).contains(&budget)
        {
            return Err(RequestError::invalid_input(format!(
                "agent_budget must be {MIN_AGENT_BUDGET}..={MAX_AGENT_BUDGET}, got {budget}"
            )));
        }
        if self.source.is_control() {
            if self.agent_budget.is_some() {
                return Err(RequestError::invalid_input(
                    "agent_budget is not accepted for pause/stop",
                ));
            }
            if self.args.is_some() {
                return Err(RequestError::invalid_input(
                    "args is not accepted for pause/stop",
                ));
            }
            if self.validate_only {
                return Err(RequestError::invalid_input(
                    "validate_only is not accepted for pause/stop",
                ));
            }
        }
        if self.source.is_resume() && self.validate_only {
            return Err(RequestError::invalid_input(
                "validate_only is not accepted for resume",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlAction {
    Pause,
    Stop,
}

#[derive(Debug, Clone)]
pub(crate) enum PreparedRequest {
    Validate {
        workflow: ResolvedWorkflow,
        args: Option<Value>,
        agent_budget: u64,
    },
    Launch {
        workflow: ResolvedWorkflow,
        args: Value,
        agent_budget: Option<u64>,
        resume_run_id: Option<String>,
    },
    Control {
        action: ControlAction,
        run_id: String,
    },
}

#[derive(Debug)]
pub(crate) struct RequestError {
    code: &'static str,
    detail: String,
}

impl RequestError {
    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn detail(&self) -> &str {
        &self.detail
    }

    fn invalid_input(detail: impl Into<String>) -> Self {
        Self {
            code: "workflow_invalid_input",
            detail: detail.into(),
        }
    }

    pub(crate) fn disabled() -> Self {
        Self {
            code: "workflows_disabled",
            detail: "Background workflows are disabled for this session \
                     ([features] workflows = true / config flag)."
                .to_string(),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn not_available() -> Self {
        Self {
            code: "workflow_not_available",
            detail: "workflow manager is not initialized for this session".to_string(),
        }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for RequestError {}

impl From<RegistryError> for RequestError {
    fn from(error: RegistryError) -> Self {
        let code = match &error {
            RegistryError::UnknownName(_) => "workflow_not_found",
            other => other.code(),
        };
        Self {
            code,
            detail: error.to_string(),
        }
    }
}

/// Read-only view of run state needed to resolve `resume` and the
/// "unique active candidate" shorthand for `pause`/`stop`.
pub(crate) trait RunScriptLookup {
    /// Exact run id or unambiguous run-id prefix.
    fn find_run_id(&self, key: &str) -> Option<String>;
    /// Frozen `script.rhai` of a run.
    fn script_copy_for(&self, run_id: &str) -> Option<String>;
    /// Frozen `args.json` of a run (used by reference semantics).
    fn args_copy_for(&self, run_id: &str) -> Option<Value>;
    /// Non-terminal run ids, in creation order.
    fn active_run_ids(&self) -> Vec<String>;
}

pub(crate) struct RequestService<'a> {
    registry: &'a WorkflowRegistry,
    runs: &'a dyn RunScriptLookup,
    paths: Arc<WorkflowPaths>,
    cwd: PathBuf,
    enabled: bool,
    default_agent_budget: u64,
}

impl<'a> RequestService<'a> {
    pub(crate) fn new(
        registry: &'a WorkflowRegistry,
        runs: &'a dyn RunScriptLookup,
        paths: Arc<WorkflowPaths>,
        cwd: PathBuf,
        enabled: bool,
    ) -> Self {
        Self {
            registry,
            runs,
            paths,
            cwd,
            enabled,
            default_agent_budget: DEFAULT_AGENT_BUDGET,
        }
    }

    /// Adopt `[workflow] default_agent_budget` instead of the built-in default.
    pub(crate) fn with_default_agent_budget(mut self, budget: u64) -> Self {
        self.default_agent_budget = budget;
        self
    }

    pub(crate) fn prepare(
        &self,
        request: &WorkflowRequest,
    ) -> Result<PreparedRequest, RequestError> {
        if !self.enabled {
            return Err(RequestError::disabled());
        }
        request.validate()?;

        match &request.source {
            WorkflowSource::Pause { run_id } => Ok(PreparedRequest::Control {
                action: ControlAction::Pause,
                run_id: self.resolve_control_run(run_id.as_deref())?,
            }),
            WorkflowSource::Stop { run_id } => Ok(PreparedRequest::Control {
                action: ControlAction::Stop,
                run_id: self.resolve_control_run(run_id.as_deref())?,
            }),
            WorkflowSource::Resume { resume_from_run_id } => {
                let run_id =
                    self.runs
                        .find_run_id(resume_from_run_id)
                        .ok_or_else(|| RequestError {
                            code: "workflow_resume_unknown_run",
                            detail: format!(
                                "no workflow run with a persisted script matches \
                             {resume_from_run_id:?} in this session"
                            ),
                        })?;
                let script = self
                    .runs
                    .script_copy_for(&run_id)
                    .ok_or_else(|| RequestError {
                        code: "workflow_resume_unknown_run",
                        detail: format!("workflow run {run_id} has no persisted script"),
                    })?;
                let workflow = resolve_inline(script)?;
                let args = self.runs.args_copy_for(&run_id).unwrap_or(Value::Null);
                Ok(PreparedRequest::Launch {
                    workflow,
                    args,
                    agent_budget: request.agent_budget,
                    resume_run_id: Some(run_id),
                })
            }
            source => {
                let workflow = match source {
                    WorkflowSource::Name { name } => self.registry.resolve_by_name(name)?,
                    WorkflowSource::Script { script } => resolve_inline(script.clone())?,
                    WorkflowSource::ScriptPath { script_path } => {
                        resolve_by_path(Path::new(script_path), &self.cwd, &self.paths)?
                    }
                    _ => unreachable!("control and resume are handled above"),
                };
                if request.validate_only {
                    Ok(PreparedRequest::Validate {
                        workflow,
                        args: request.args.clone(),
                        agent_budget: request.agent_budget.unwrap_or(self.default_agent_budget),
                    })
                } else {
                    Ok(PreparedRequest::Launch {
                        workflow,
                        args: request.args.clone().unwrap_or(Value::Null),
                        agent_budget: request.agent_budget,
                        resume_run_id: None,
                    })
                }
            }
        }
    }

    fn resolve_control_run(&self, explicit: Option<&str>) -> Result<String, RequestError> {
        if let Some(key) = explicit {
            return self.runs.find_run_id(key).ok_or_else(|| RequestError {
                code: "workflow_control_unknown_run",
                detail: format!("no workflow run matches {key:?} in this session"),
            });
        }
        let active = self.runs.active_run_ids();
        match active.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(RequestError {
                code: "workflow_control_unknown_run",
                detail: "no active workflow run to control; pass run_id".to_string(),
            }),
            many => Err(RequestError::invalid_input(format!(
                "run_id is required when more than one run is active: {}",
                many.join(", ")
            ))),
        }
    }
}

struct NamedArgs {
    args: Value,
    budget: Option<u64>,
    effort: Option<String>,
}

#[cfg(test)]
fn named_args(
    input: Option<Value>,
    budget: Option<u32>,
    effort: Option<String>,
) -> Result<NamedArgs, WorkflowControlError> {
    parse_named_args(input, budget, effort, &[])
}

fn parse_named_args(
    input: Option<Value>,
    budget: Option<u32>,
    effort: Option<String>,
    presets: &[codex_protocol::openai_models::ReasoningEffortPreset],
) -> Result<NamedArgs, WorkflowControlError> {
    use WorkflowControlError::LaunchFailed;
    let args = match input {
        Some(Value::String(text)) if text.trim().is_empty() => Value::Null,
        Some(Value::String(text)) => match serde_json::from_str::<Value>(&text) {
            Ok(object @ Value::Object(_)) => object,
            _ => serde_json::json!({"query":text.trim(),"objective":text.trim()}),
        },
        Some(value) => value,
        None => Value::Null,
    };
    let budget = match (budget, args.get("agent_budget")) {
        (Some(_), Some(_)) => {
            return Err(LaunchFailed(
                "set agent_budget once, using either the flag or JSON".into(),
            ));
        }
        (Some(value), None) => Some(u64::from(value)),
        (None, Some(value)) => Some(
            value
                .as_u64()
                .ok_or_else(|| LaunchFailed("agent_budget must be a positive integer".into()))?,
        ),
        (None, None) => None,
    };
    if budget.is_some_and(|value| !(MIN_AGENT_BUDGET..=MAX_AGENT_BUDGET).contains(&value)) {
        return Err(LaunchFailed(format!(
            "agent_budget must be {MIN_AGENT_BUDGET}..={MAX_AGENT_BUDGET}"
        )));
    }
    let effort = match (effort, args.get("effort").filter(|v| !v.is_null())) {
        (Some(_), Some(_)) => {
            return Err(LaunchFailed(
                "set effort once, using either the flag or JSON".into(),
            ));
        }
        (value, None) => value,
        (None, Some(value)) => Some(
            value
                .as_str()
                .ok_or_else(|| LaunchFailed("effort must be a string".into()))?
                .to_owned(),
        ),
    };
    let effort = effort
        .map(|value| {
            use codex_protocol::openai_models::ReasoningEffort;
            if let Some(preset) = presets
                .iter()
                .find(|p| p.effort.as_str().eq_ignore_ascii_case(value.trim()))
            {
                return Ok(preset.effort.as_str().to_owned());
            }
            match value.trim().to_ascii_lowercase().parse::<ReasoningEffort>() {
                Ok(ReasoningEffort::Custom(_)) | Err(_) => {
                    Err(LaunchFailed(format!("unknown reasoning effort '{value}'")))
                }
                Ok(parsed) => Ok(parsed.as_str().to_owned()),
            }
        })
        .transpose()?;
    Ok(NamedArgs {
        args,
        budget,
        effort,
    })
}

impl WorkflowManager {
    pub async fn start_named(
        &self,
        name: String,
        agent_budget: Option<u32>,
        effort: Option<String>,
        args: Option<Value>,
    ) -> Result<WorkflowRunSummary, WorkflowControlError> {
        self.start_named_with_efforts(name, agent_budget, effort, args, &[])
            .await
    }

    pub async fn start_named_with_efforts(
        &self,
        name: String,
        agent_budget: Option<u32>,
        effort: Option<String>,
        args: Option<Value>,
        presets: &[codex_protocol::openai_models::ReasoningEffortPreset],
    ) -> Result<WorkflowRunSummary, WorkflowControlError> {
        let options = parse_named_args(args, agent_budget, effort, presets)?;
        let workflow = self
            .registry()?
            .resolve_by_name(name.trim())
            .map_err(|error| WorkflowControlError::LaunchFailed(error.to_string()))?;
        let launched =
            self.launch_prepared(workflow, options.args, options.budget, options.effort, true)?;
        self.run_summary(&launched.run_id)
            .ok_or(WorkflowControlError::RunNotFound(launched.run_id))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) struct GrokImportReport {
    pub imported: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub rejected: Vec<(String, String)>,
}

/// P2 explicit migration of `~/.codex/workflows/*.rhai`. Never runs implicitly:
/// the caller must invoke this function, and nothing outside `codex_dir` is read.
#[allow(dead_code)]
pub(crate) fn import_grok(
    codex_dir: &Path,
    paths: &WorkflowPaths,
) -> Result<GrokImportReport, RequestError> {
    let mut report = GrokImportReport::default();
    let Ok(metadata) = std::fs::symlink_metadata(codex_dir) else {
        return Ok(report);
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(RequestError::invalid_input(format!(
            "codex import source must be a real directory: {}",
            codex_dir.display()
        )));
    }
    let Ok(read_dir) = std::fs::read_dir(codex_dir) else {
        return Ok(report);
    };
    let mut paths_to_import: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("rhai"))
        .collect();
    paths_to_import.sort();

    for path in paths_to_import {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let result = (|| {
            let script = read_trusted_source(&path)?;
            if script.len() as u64 > MAX_GROK_IMPORT_BYTES {
                return Err(RegistryError::SourceTooLarge {
                    path: path.display().to_string(),
                    limit: MAX_GROK_IMPORT_BYTES as usize,
                });
            }
            let meta = codex_workflow::extract_meta(&script)?;
            super::registry::validate_name(&meta.name)?;
            let stem = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default();
            if stem != meta.name {
                return Err(RegistryError::FilenameMismatch {
                    filename: file_name.clone(),
                    name: meta.name,
                });
            }
            Ok::<_, RegistryError>((meta.name, script))
        })();
        match result {
            Ok((name, script)) => match save_user_workflow(paths, &name, &script) {
                Ok(_) => report.imported.push(name),
                Err(RegistryError::SaveExists { .. }) => report.skipped_existing.push(name),
                Err(error) => report.rejected.push((file_name, error.to_string())),
            },
            Err(error) => report.rejected.push((file_name, error.to_string())),
        }
    }
    Ok(report)
}

/// Phase metadata surfaced by a successful validation.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)]
pub(crate) struct ValidationSummary {
    pub name: String,
    pub phases: Vec<PhaseMeta>,
}

#[cfg(test)]
#[path = "request_service_tests.rs"]
mod tests;
