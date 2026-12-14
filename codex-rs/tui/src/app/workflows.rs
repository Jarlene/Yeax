//! `/workflow` and `/workflows` handling for the TUI.
//!
//! Launch and manage runs via the current thread's app-server. No model turn is required.

mod agent_transcript;
mod dashboard;
pub(super) use dashboard::PhaseSelection;

use super::App;
use crate::app_event::AppEvent;
use crate::app_server_session::AppServerSession;
use crate::history_cell::WorkflowHistoryCell;
use codex_app_server_client::TypedRequestError;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::WorkflowControlResponse;
use codex_app_server_protocol::WorkflowErrorData;
use codex_app_server_protocol::WorkflowListParams;
use codex_app_server_protocol::WorkflowListResponse;
use codex_app_server_protocol::WorkflowPauseParams;
use codex_app_server_protocol::WorkflowResumeParams;
use codex_app_server_protocol::WorkflowSaveParams;
use codex_app_server_protocol::WorkflowSaveResponse;
use codex_app_server_protocol::WorkflowStartParams;
use codex_app_server_protocol::WorkflowStopParams;
use codex_app_server_protocol::WorkflowUpdatedNotification;
use codex_protocol::ThreadId;
use serde_json::Value;
use std::fmt;
use std::time::Duration;
use std::time::Instant;
use uuid::Uuid;

pub(crate) const WORKFLOW_USAGE: &str = "Usage: /workflow <name> [--agent-budget N] [--effort LEVEL] [args] | runs | pause [run_id] | resume [run_id] [--agent-budget N] | stop [run_id] | save <name> [run_id]";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WorkflowStartArgs {
    pub name: String,
    pub agent_budget: Option<u32>,
    pub effort: Option<String>,
    /// JSON object form supplied on the command line.
    pub args: Option<Value>,
    /// Let the server bind free text using the selected workflow metadata.
    pub args_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkflowCommand {
    Start(WorkflowStartArgs),
    Complete(String),
    Overview,
    Catalog,
    Detail(String),
    Runs {
        include_completed: bool,
    },
    Pause {
        run_id: Option<String>,
    },
    Resume {
        run_id: Option<String>,
        agent_budget: Option<u32>,
    },
    Stop {
        run_id: Option<String>,
    },
    Save {
        name: String,
        run_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkflowCommandError {
    Usage,
    EmptyName,
    InvalidAgentBudget(String),
    DuplicateFlag(&'static str),
    UnknownFlag(String),
    /// A control command omitted `run_id` while the session has no single active run.
    MissingRunId,
}

impl fmt::Display for WorkflowCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage => formatter.write_str(WORKFLOW_USAGE),
            Self::EmptyName => formatter.write_str("workflow name must not be empty"),
            Self::InvalidAgentBudget(raw) => write!(
                formatter,
                "invalid --agent-budget {raw:?}: expected an integer in 1..=1024"
            ),
            Self::DuplicateFlag(flag) => write!(formatter, "{flag} was provided more than once"),
            Self::UnknownFlag(flag) => write!(formatter, "unknown workflow flag {flag:?}"),
            Self::MissingRunId => formatter.write_str(
                "run_id is required: pass it explicitly or keep exactly one active workflow run",
            ),
        }
    }
}

impl std::error::Error for WorkflowCommandError {}

/// Splits on whitespace while keeping JSON object/array arguments together.
fn tokenize(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for ch in input.chars() {
        if in_string {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                current.push(ch);
            }
            '{' | '[' => {
                depth += 1;
                current.push(ch);
            }
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ch if ch.is_whitespace() && depth == 0 => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            ch => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn parse_budget(raw: &str) -> Result<u32, WorkflowCommandError> {
    raw.parse::<u32>()
        .ok()
        .filter(|v| (1..=1024).contains(v))
        .ok_or_else(|| WorkflowCommandError::InvalidAgentBudget(raw.to_string()))
}

pub(crate) fn parse_workflow_command(input: &str) -> Result<WorkflowCommand, WorkflowCommandError> {
    let mut tokens = tokenize(input.trim());
    // Yeah accepts both "/workflow pause review" and "/workflow review pause".
    let control = |value: &str| matches!(value, "pause" | "resume" | "stop" | "save");
    if tokens.len() == 2 && !control(&tokens[0]) && control(&tokens[1]) {
        tokens.swap(0, 1);
    }
    let Some(head) = tokens.first() else {
        return Err(WorkflowCommandError::Usage);
    };
    match head.to_ascii_lowercase().as_str() {
        // A bare control always opens the run picker, even for one run.
        "pause" | "resume" | "stop" | "save" if tokens.len() == 1 => Ok(WorkflowCommand::Runs {
            include_completed: true,
        }),
        "runs" | "list" => {
            if tokens.len() > 1 {
                return Err(WorkflowCommandError::Usage);
            }
            Ok(WorkflowCommand::Runs {
                include_completed: true,
            })
        }
        "resume" => {
            let mut run_id = None;
            let mut agent_budget = None;
            let mut args = tokens.iter().skip(1);
            while let Some(arg) = args.next() {
                if arg == "--agent-budget" || arg.starts_with("--agent-budget=") {
                    if agent_budget.is_some() {
                        return Err(WorkflowCommandError::DuplicateFlag("--agent-budget"));
                    }
                    let raw = arg
                        .strip_prefix("--agent-budget=")
                        .or_else(|| args.next().map(String::as_str))
                        .ok_or(WorkflowCommandError::Usage)?;
                    agent_budget = Some(parse_budget(raw)?);
                } else if arg.starts_with("--") {
                    return Err(WorkflowCommandError::UnknownFlag(arg.clone()));
                } else if run_id.replace(arg.clone()).is_some() {
                    return Err(WorkflowCommandError::Usage);
                }
            }
            Ok(WorkflowCommand::Resume {
                run_id,
                agent_budget,
            })
        }
        "pause" | "stop" => {
            if tokens.len() > 2 {
                return Err(WorkflowCommandError::Usage);
            }
            let run_id = tokens.get(1).cloned();
            Ok(match head.to_ascii_lowercase().as_str() {
                "pause" => WorkflowCommand::Pause { run_id },
                _ => WorkflowCommand::Stop { run_id },
            })
        }
        "save" => {
            if tokens.len() > 3 {
                return Err(WorkflowCommandError::Usage);
            }
            let Some(name) = tokens.get(1).cloned() else {
                return Err(WorkflowCommandError::Usage);
            };
            if name.is_empty() {
                return Err(WorkflowCommandError::EmptyName);
            }
            Ok(WorkflowCommand::Save {
                name,
                run_id: tokens.get(2).cloned(),
            })
        }
        _ => parse_start(&tokens),
    }
}

fn parse_start(tokens: &[String]) -> Result<WorkflowCommand, WorkflowCommandError> {
    let name = tokens[0].clone();
    if name.is_empty() {
        return Err(WorkflowCommandError::EmptyName);
    }
    let mut start = WorkflowStartArgs {
        name,
        ..Default::default()
    };
    let mut rest = Vec::new();
    let mut index = 1;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        let (flag, inline) = token
            .split_once('=')
            .filter(|(flag, _)| flag.starts_with("--"))
            .map_or((token, None), |(flag, value)| (flag, Some(value)));
        let mut next = || {
            if let Some(value) = inline {
                return Ok(value.to_string());
            }
            index += 1;
            tokens
                .get(index)
                .cloned()
                .ok_or(WorkflowCommandError::Usage)
        };
        match flag {
            "--" => {
                rest.extend_from_slice(&tokens[index + 1..]);
                break;
            }
            "--agent-budget" => {
                if start.agent_budget.is_some() {
                    return Err(WorkflowCommandError::DuplicateFlag("--agent-budget"));
                }
                let raw = next()?;
                start.agent_budget = Some(parse_budget(&raw)?);
            }
            "--effort" => {
                if start.effort.is_some() {
                    return Err(WorkflowCommandError::DuplicateFlag("--effort"));
                }
                let raw = next()?;
                if raw.is_empty() {
                    return Err(WorkflowCommandError::Usage);
                }
                start.effort = Some(raw);
            }
            flag if flag.starts_with("--") => {
                return Err(WorkflowCommandError::UnknownFlag(flag.to_string()));
            }
            _ => {
                rest.extend_from_slice(&tokens[index..]);
                break;
            }
        }
        index += 1;
    }
    let joined = rest.join(" ");
    if !joined.is_empty() {
        if let Ok(value @ Value::Object(_)) = serde_json::from_str::<Value>(joined.trim()) {
            start.args = Some(value);
        } else {
            start.args_text = Some(joined);
        }
    }
    Ok(WorkflowCommand::Start(start))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkflowRequest {
    Start(WorkflowStartParams),
    List(WorkflowListParams),
    Pause(WorkflowPauseParams),
    Resume(WorkflowResumeParams),
    Stop(WorkflowStopParams),
    Save(WorkflowSaveParams),
}

impl WorkflowRequest {
    pub(crate) fn method(&self) -> &'static str {
        match self {
            Self::Start(_) => "workflow/start",
            Self::List(_) => "workflow/list",
            Self::Pause(_) => "workflow/pause",
            Self::Resume(_) => "workflow/resume",
            Self::Stop(_) => "workflow/stop",
            Self::Save(_) => "workflow/save",
        }
    }

    /// Typed requests are built inline in `handle_workflow_command`; the plain
    /// conversion is used by the DTO contract tests.
    #[cfg(test)]
    pub(crate) fn into_client_request(self, request_id: RequestId) -> ClientRequest {
        match self {
            Self::Start(params) => ClientRequest::WorkflowStart { request_id, params },
            Self::List(params) => ClientRequest::WorkflowList { request_id, params },
            Self::Pause(params) => ClientRequest::WorkflowPause { request_id, params },
            Self::Resume(params) => ClientRequest::WorkflowResume { request_id, params },
            Self::Stop(params) => ClientRequest::WorkflowStop { request_id, params },
            Self::Save(params) => ClientRequest::WorkflowSave { request_id, params },
        }
    }
}

/// Build the typed request for the active thread.
pub(crate) fn build_workflow_request(
    command: &WorkflowCommand,
    thread_id: &str,
    unique_active_run_id: Option<&str>,
) -> Result<WorkflowRequest, WorkflowCommandError> {
    let control_run_id = |run_id: &Option<String>| {
        run_id
            .clone()
            .or_else(|| unique_active_run_id.map(ToString::to_string))
            .ok_or(WorkflowCommandError::MissingRunId)
    };
    Ok(match command {
        WorkflowCommand::Start(start) => WorkflowRequest::Start(WorkflowStartParams {
            thread_id: thread_id.to_string(),
            name: start.name.clone(),
            agent_budget: start.agent_budget,
            effort: start.effort.clone(),
            args: start
                .args
                .clone()
                .or_else(|| start.args_text.clone().map(Value::String)),
        }),
        WorkflowCommand::Complete(_)
        | WorkflowCommand::Overview
        | WorkflowCommand::Catalog
        | WorkflowCommand::Detail(_) => WorkflowRequest::List(WorkflowListParams {
            thread_id: thread_id.to_string(),
            include_completed: true,
        }),
        WorkflowCommand::Runs { include_completed } => WorkflowRequest::List(WorkflowListParams {
            thread_id: thread_id.to_string(),
            include_completed: *include_completed,
        }),
        WorkflowCommand::Pause { run_id } => WorkflowRequest::Pause(WorkflowPauseParams {
            thread_id: thread_id.to_string(),
            run_id: control_run_id(run_id)?,
        }),
        WorkflowCommand::Resume {
            run_id,
            agent_budget,
        } => WorkflowRequest::Resume(WorkflowResumeParams {
            agent_budget: *agent_budget,
            thread_id: thread_id.to_string(),
            run_id: control_run_id(run_id)?,
        }),
        WorkflowCommand::Stop { run_id } => WorkflowRequest::Stop(WorkflowStopParams {
            thread_id: thread_id.to_string(),
            run_id: control_run_id(run_id)?,
        }),
        WorkflowCommand::Save { name, run_id } => {
            if name.is_empty() {
                return Err(WorkflowCommandError::EmptyName);
            }
            WorkflowRequest::Save(WorkflowSaveParams {
                thread_id: thread_id.to_string(),
                run_id: run_id.clone().unwrap_or_else(|| name.clone()),
                name: name.clone(),
            })
        }
    })
}

/// Renders the stable workflow error code carried by an app-server error.
///
/// Only the nine registered codes deserialize; anything else renders as
/// `unknown` so unknown server codes never leak into the transcript verbatim.
pub(crate) fn render_request_error(error: &TypedRequestError) -> Vec<String> {
    match error {
        TypedRequestError::Server { method, source } => {
            if crate::app_server_session::is_method_not_found(error) {
                return vec![format!(
                    "This App Server does not support {method}. Update the server or start Yeax locally with --no-daemon."
                )];
            }
            let data = source
                .data
                .as_ref()
                .and_then(|value| serde_json::from_value::<WorkflowErrorData>(value.clone()).ok());
            let code = data
                .as_ref()
                .map(|data| data.code.as_str())
                .unwrap_or("unknown");
            let mut lines = vec![format!("{method} failed: {code} ({})", source.message)];
            if let Some(detail) = data.and_then(|data| data.detail) {
                lines.push(format!("detail: {detail}"));
            }
            lines
        }
        TypedRequestError::Transport { method, source } => {
            vec![format!("{method} transport error: {source}")]
        }
        TypedRequestError::Deserialize { method, source } => {
            vec![format!("{method} response decode error: {source}")]
        }
    }
}

enum WorkflowRequestOutcome {
    List(WorkflowListResponse),
    Control(WorkflowControlResponse),
    Saved(WorkflowSaveResponse),
}

fn completions(text: &str, list: &WorkflowListResponse, efforts: &[String]) -> Vec<String> {
    let Some(input) = text.strip_prefix("/workflow ") else {
        return Vec::new();
    };
    let args = input.trim_start();
    let (base, prefix) = args.rsplit_once(char::is_whitespace).unwrap_or(("", args));
    let mut tokens = base.split_whitespace();
    let Some(head) = tokens.next() else {
        return list
            .names
            .iter()
            .map(String::as_str)
            .chain(["runs", "pause", "resume", "stop", "save"])
            .filter(|item| item.starts_with(prefix))
            .map(|item| format!("/workflow {item} "))
            .collect();
    };
    if matches!(head, "pause" | "resume" | "stop" | "save") {
        if tokens.next().is_some() {
            return Vec::new();
        }
        return list
            .runs
            .iter()
            .filter(|run| {
                (run.name.starts_with(prefix) || run.run_id.starts_with(prefix))
                    && match head {
                        "pause" => run.status == "active",
                        "resume" => {
                            !matches!(run.status.as_str(), "active" | "complete" | "interrupted")
                        }
                        "stop" => !matches!(
                            run.status.as_str(),
                            "complete" | "failed" | "cancelled" | "interrupted" | "budget_limited"
                        ),
                        "save" => !list.names.contains(&run.name),
                        _ => true,
                    }
            })
            .map(|run| {
                if head == "save" {
                    format!("/workflow save {} {}", run.name, run.run_id)
                } else {
                    format!("/workflow {head} {}", run.run_id)
                }
            })
            .collect();
    }
    if !list.names.iter().any(|name| name == head) {
        return Vec::new();
    }
    let mut used = Vec::new();
    let mut awaiting_effort = false;
    while let Some(token) = tokens.next() {
        let flag = token.split_once('=').map_or(token, |(flag, _)| flag);
        if !matches!(flag, "--effort" | "--agent-budget") {
            return Vec::new();
        }
        used.push(flag);
        if flag == token && tokens.next().is_none() {
            if flag == "--agent-budget" {
                return Vec::new();
            }
            awaiting_effort = true;
        }
    }
    if awaiting_effort || prefix.starts_with("--effort=") {
        let value = prefix.strip_prefix("--effort=").unwrap_or(prefix);
        let before = &text[..text.len() - value.len()];
        return efforts
            .iter()
            .filter(|item| item.starts_with(value))
            .map(|item| format!("{before}{item} "))
            .collect();
    }
    ["--agent-budget", "--effort"]
        .iter()
        .filter(|flag| flag.starts_with(prefix) && !used.contains(flag))
        .map(|flag| format!("/workflow {base} {flag} "))
        .collect()
}

impl App {
    /// Hydrate once on the first frame of a new or resumed thread, without
    /// blocking input while a remote app-server scans the workflow catalog.
    pub(super) fn hydrate_workflows_if_needed(&mut self, server: &AppServerSession) {
        let Some(thread_id) = self.chat_widget.thread_id() else {
            return;
        };
        if self.workflow_cards.hydrated_thread == Some(thread_id)
            || self.reconnect.offline
            || !self
                .chat_widget
                .config_ref()
                .features
                .enabled(codex_features::Feature::Workflows)
        {
            return;
        }
        self.workflow_cards.select_thread(&thread_id.to_string());
        self.workflow_cards.hydrated_thread = Some(thread_id);
        let handle = server.request_handle();
        let tx = self.app_event_tx.clone();
        tokio::spawn(async move {
            let request = ClientRequest::WorkflowList {
                request_id: RequestId::String(format!("workflow-restore-{}", Uuid::new_v4())),
                params: WorkflowListParams {
                    thread_id: thread_id.to_string(),
                    include_completed: true,
                },
            };
            if let Ok(Ok(response)) = tokio::time::timeout(
                REQUEST_TIMEOUT,
                handle.request_typed::<WorkflowListResponse>(request),
            )
            .await
            {
                tx.send(AppEvent::WorkflowHydrated {
                    thread_id,
                    response,
                });
            }
        });
    }

    pub(super) fn apply_restored_workflows(
        &mut self,
        thread_id: ThreadId,
        response: WorkflowListResponse,
    ) {
        if self.chat_widget.thread_id() != Some(thread_id) {
            return;
        }
        self.workflow_cards.select_thread(&thread_id.to_string());
        self.chat_widget.set_workflow_catalog(&response.catalog);
        self.workflow_cards.names = response.names;
        for snapshot in &response.snapshots {
            self.apply_workflow_update(snapshot);
        }
        self.workflow_cards
            .apply_summaries(&response.runs, Instant::now());
        self.sync_workflow_agents();
        self.repaint_agents_overview();
    }

    fn show_workflow_catalog(
        &mut self,
        thread_id: ThreadId,
        entries: Vec<codex_app_server_protocol::WorkflowCatalogEntry>,
    ) {
        use crate::bottom_pane::{SelectionItem, SelectionViewParams};
        let mut items = vec![SelectionItem {
            name: "View runs".into(),
            actions: vec![Box::new(move |tx| {
                tx.send(AppEvent::WorkflowCommand {
                    thread_id,
                    command: WorkflowCommand::Runs {
                        include_completed: true,
                    },
                })
            })],
            dismiss_on_select: true,
            ..Default::default()
        }];
        items.extend(entries.into_iter().map(|entry| {
            let name = entry.name;
            let info = [Some(entry.description), entry.when_to_use, entry.path]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            SelectionItem {
                name: format!("/{name}"),
                category_tag: Some(entry.scope),
                search_value: Some(format!("{name} {info}")),
                description: Some(info),
                actions: vec![Box::new(move |tx| {
                    tx.send(AppEvent::WorkflowDraft(format!("/workflow {name} ")))
                })],
                dismiss_on_select: true,
                ..Default::default()
            }
        }));
        self.chat_widget.show_selection_view(SelectionViewParams {
            title: Some("Workflows".into()),
            is_searchable: true,
            search_mode: crate::bottom_pane::SearchMode::Fuzzy,
            search_placeholder: Some("Search by workflow name or description".into()),
            items,
            ..SelectionViewParams::picker()
        });
    }

    fn show_workflow_completions(&mut self, original: String, response: &WorkflowListResponse) {
        use crate::bottom_pane::SelectionItem;
        use crate::bottom_pane::SelectionViewParams;
        let efforts: Vec<_> = self
            .chat_widget
            .current_model_preset()
            .into_iter()
            .flat_map(|preset| preset.supported_reasoning_efforts)
            .map(|entry| entry.effort.to_string())
            .collect();
        let items: Vec<_> = completions(&original, response, &efforts)
            .into_iter()
            .map(|replacement| {
                let original = original.clone();
                let description = response
                    .runs
                    .iter()
                    .find(|r| replacement.ends_with(&r.run_id))
                    .map(|r| format!("{} · {}", r.name, r.status));
                SelectionItem {
                    name: replacement.clone(),
                    description,
                    actions: vec![Box::new(move |tx| {
                        tx.send(AppEvent::WorkflowApplyCompletion {
                            original: original.clone(),
                            replacement: replacement.clone(),
                        })
                    })],
                    dismiss_on_select: true,
                    ..Default::default()
                }
            })
            .collect();
        if !items.is_empty() {
            self.chat_widget.show_selection_view(SelectionViewParams {
                title: Some("Workflow".to_string()),
                items,
                ..SelectionViewParams::picker()
            });
        }
    }

    /// `/workflow ...` and `/workflows` entry point.
    pub(super) async fn handle_workflow_command(
        &mut self,
        app_server: &AppServerSession,
        thread_id: ThreadId,
        command: WorkflowCommand,
    ) {
        self.workflow_cards.select_thread(&thread_id.to_string());
        if let WorkflowCommand::Complete(text) = &command
            && !self.workflow_cards.names.is_empty()
            && !matches!(
                text.split_whitespace().nth(1),
                Some("pause" | "resume" | "stop" | "save")
            )
        {
            self.show_workflow_completions(
                text.clone(),
                &WorkflowListResponse {
                    catalog: vec![],
                    names: self.workflow_cards.names.clone(),
                    runs: vec![],
                    snapshots: vec![],
                },
            );
            return;
        }
        let active_run_id = self
            .workflow_cards
            .unique_active_run_id()
            .map(ToString::to_string);
        let request = match build_workflow_request(
            &command,
            &thread_id.to_string(),
            active_run_id.as_deref(),
        ) {
            Ok(request) => request,
            Err(error) => {
                self.chat_widget.add_error_message(error.to_string());
                return;
            }
        };
        let method = request.method();
        let request_id = RequestId::String(format!(
            "workflow-{}-{}",
            method.replace('/', "-"),
            Uuid::new_v4()
        ));
        let request_handle = app_server.request_handle();
        let result = tokio::time::timeout(REQUEST_TIMEOUT, async move {
            match request {
                WorkflowRequest::Start(params) => request_handle
                    .request_typed::<WorkflowControlResponse>(ClientRequest::WorkflowStart {
                        request_id,
                        params,
                    })
                    .await
                    .map(WorkflowRequestOutcome::Control),
                WorkflowRequest::List(params) => request_handle
                    .request_typed::<WorkflowListResponse>(ClientRequest::WorkflowList {
                        request_id,
                        params,
                    })
                    .await
                    .map(WorkflowRequestOutcome::List),
                WorkflowRequest::Pause(params) => request_handle
                    .request_typed::<WorkflowControlResponse>(ClientRequest::WorkflowPause {
                        request_id,
                        params,
                    })
                    .await
                    .map(WorkflowRequestOutcome::Control),
                WorkflowRequest::Resume(params) => request_handle
                    .request_typed::<WorkflowControlResponse>(ClientRequest::WorkflowResume {
                        request_id,
                        params,
                    })
                    .await
                    .map(WorkflowRequestOutcome::Control),
                WorkflowRequest::Stop(params) => request_handle
                    .request_typed::<WorkflowControlResponse>(ClientRequest::WorkflowStop {
                        request_id,
                        params,
                    })
                    .await
                    .map(WorkflowRequestOutcome::Control),
                WorkflowRequest::Save(params) => request_handle
                    .request_typed::<WorkflowSaveResponse>(ClientRequest::WorkflowSave {
                        request_id,
                        params,
                    })
                    .await
                    .map(WorkflowRequestOutcome::Saved),
            }
        })
        .await;

        let now = Instant::now();
        let lines = match result {
            Ok(Ok(WorkflowRequestOutcome::List(response))) => {
                self.chat_widget.set_workflow_catalog(&response.catalog);
                self.workflow_cards.names = response.names.clone();
                for snapshot in &response.snapshots {
                    self.workflow_cards.apply_update(snapshot, now);
                }
                self.workflow_cards.apply_summaries(&response.runs, now);
                self.sync_workflow_agents();
                self.repaint_agents_overview();
                if matches!(command, WorkflowCommand::Catalog) && !response.catalog.is_empty() {
                    self.show_workflow_catalog(thread_id, response.catalog);
                    return;
                }
                if matches!(
                    command,
                    WorkflowCommand::Overview | WorkflowCommand::Runs { .. }
                ) {
                    self.open_command_center(app_server, true);
                    return;
                }
                if let WorkflowCommand::Complete(original) = command {
                    self.show_workflow_completions(original, &response);
                    return;
                }
                let workflow_agents: std::collections::BTreeSet<_> = response
                    .snapshots
                    .iter()
                    .flat_map(|run| &run.agents)
                    .map(|agent| agent.agent_id.as_str())
                    .collect();
                let standalone = self
                    .agents()
                    .visible_threads()
                    .into_iter()
                    .filter(|(id, entry)| {
                        Some(*id) != self.root_thread_id()
                            && entry.is_running
                            && !entry.is_closed
                            && !workflow_agents.contains(id.to_string().as_str())
                    })
                    .map(|(id, _)| (id, self.thread_label(id)))
                    .collect();
                let view = dashboard::Dashboard::new(
                    thread_id,
                    self.app_event_tx.clone(),
                    self.workflow_cards.subscribe(),
                    response.names,
                )
                .with_threads(standalone);
                let view = match command {
                    WorkflowCommand::Detail(id) => view.focus(id),
                    _ => view,
                };
                self.chat_widget.show_bottom_pane_view(Box::new(view));
                return;
            }
            Ok(Ok(WorkflowRequestOutcome::Control(response))) => {
                self.workflow_cards
                    .apply_summaries(std::slice::from_ref(&response.run), now);
                self.repaint_agents_overview();
                // Keep the acknowledgement and subsequent snapshots on the same card.
                if let Some(card) = self.workflow_cards.card(&response.run.run_id) {
                    self.insert_workflow_cell(WorkflowHistoryCell::from_card(card, now));
                }
                return;
            }
            Ok(Ok(WorkflowRequestOutcome::Saved(response))) => {
                self.workflow_cards.hydrated_thread = None;
                vec![format!(
                    "saved workflow to {} (project scope)",
                    response.path
                )]
            }
            Ok(Err(error)) => render_request_error(&error),
            Err(_) => vec![format!(
                "{method} timed out after {}s",
                REQUEST_TIMEOUT.as_secs()
            )],
        };
        self.insert_workflow_cell(WorkflowHistoryCell::from_strings(lines));
    }

    /// Consumes `workflow/updated`; duplicate revisions produce no history row.
    pub(super) fn apply_workflow_update(&mut self, notification: &WorkflowUpdatedNotification) {
        if self
            .chat_widget
            .thread_id()
            .is_none_or(|id| id.to_string() != notification.thread_id)
        {
            return;
        }
        self.workflow_cards.select_thread(&notification.thread_id);
        let now = Instant::now();
        if crate::history_cell::WorkflowCardChange::Applied
            != self.workflow_cards.apply_update(notification, now)
        {
            return;
        }
        self.sync_workflow_agents();
        self.repaint_agents_overview();
        if let Some(card) = self.workflow_cards.card(&notification.run_id) {
            let cell = WorkflowHistoryCell::from_card(card, now);
            self.insert_workflow_cell(cell);
        }
    }

    fn insert_workflow_cell(&mut self, cell: WorkflowHistoryCell) {
        self.app_event_tx
            .send(AppEvent::InsertHistoryCell(Box::new(cell)));
    }
}

#[cfg(test)]
#[path = "workflows_tests.rs"]
mod tests;
