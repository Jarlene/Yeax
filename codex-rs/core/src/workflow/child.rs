//! Run-scoped child identity and live activity. UI retention never decides which
//! child can be resumed. Only a terminal child writes its own identity record.
use super::super::tracker::Tracker;
use super::super::{persist, registry};
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::{EventMsg, ThreadHistoryMode};
use codex_workflow::host::HostError;
use std::path::Path;
use std::sync::{Mutex, PoisonError, Weak};

#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
pub(super) struct Identity {
    pub(super) thread: ThreadId,
    pub(super) role: Option<String>,
    pub(super) model: String,
    #[serde(default = "legacy_capability_mode")]
    pub(super) capability_mode: String,
    pub(super) worktree: Option<ThreadId>,
    pub(super) history_mode: ThreadHistoryMode,
}

// Older records do not say which tools the original agent could use.
fn legacy_capability_mode() -> String {
    "read-only".into()
}

impl Identity {
    pub(super) fn save(&self, dir: &Path) -> Result<(), HostError> {
        let path = dir.join(format!("agent-{}.json", self.thread));
        let bytes = serde_json::to_vec(self).map_err(|e| HostError::Failed(e.to_string()))?;
        persist::create_new(&path, &bytes, 64 * 1024).map_err(|e| HostError::Failed(e.to_string()))
    }

    pub(super) fn load(
        dir: &Path,
        id: &str,
        role: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self, HostError> {
        let unknown =
            || HostError::Failed("resume_from must identify a finished child in this run".into());
        let thread = ThreadId::from_string(id).map_err(|_| unknown())?;
        let source = registry::read_trusted_source(&dir.join(format!("agent-{thread}.json")))
            .map_err(|_| unknown())?;
        let identity: Self = serde_json::from_str(&source).map_err(|_| unknown())?;
        if identity.thread != thread {
            return Err(unknown());
        }
        if role.is_some_and(|r| r != identity.role.as_deref().unwrap_or("general-purpose"))
            || model.is_some_and(|m| m != identity.model)
        {
            return Err(HostError::Failed(
                "resume_from must keep the original role and model".into(),
            ));
        }
        Ok(identity)
    }
}

/// Attached only to workflow children. Observe event metadata without consuming
/// the thread's event queue or sharing command arguments and reasoning content.
pub(crate) struct ChildProgress {
    pub(super) tracker: Weak<Mutex<Tracker>>,
    pub(super) id: String,
}

impl ChildProgress {
    pub(crate) fn observe(&self, event: &EventMsg) {
        let activity = match event {
            EventMsg::TokenCount(event) => {
                let Some(info) = &event.info else { return };
                if let Some(tracker) = self.tracker.upgrade() {
                    tracker
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .set_agent_progress(
                            &self.id,
                            None,
                            info.total_token_usage.total_tokens.max(0) as u64,
                            u64::try_from(info.last_token_usage.total_tokens).ok(),
                            info.model_context_window
                                .and_then(|v| u64::try_from(v).ok()),
                        );
                }
                return;
            }
            EventMsg::TurnStarted(_)
            | EventMsg::ItemCompleted(_)
            | EventMsg::ExecCommandEnd(_)
            | EventMsg::PatchApplyEnd(_)
            | EventMsg::WebSearchEnd(_)
            | EventMsg::McpToolCallEnd(_) => "Working",
            EventMsg::ExecApprovalRequest(_)
            | EventMsg::ApplyPatchApprovalRequest(_)
            | EventMsg::RequestPermissions(_) => "Awaiting approval",
            EventMsg::RequestUserInput(_) => "Awaiting input",
            EventMsg::ExecCommandBegin(_) => "Running command",
            EventMsg::PatchApplyBegin(_) => "Editing files",
            EventMsg::WebSearchBegin(_) => "Searching",
            EventMsg::McpToolCallBegin(_) => "Calling MCP tool",
            EventMsg::ItemStarted(item) => match &item.item {
                TurnItem::Reasoning(_) => "Thinking",
                TurnItem::AgentMessage(_) => "Responding",
                TurnItem::Plan(_) => "Planning",
                TurnItem::CommandExecution(_) => "Running command",
                TurnItem::FileChange(_) => "Editing files",
                TurnItem::WebSearch(_) => "Searching",
                TurnItem::ContextCompaction(_) => "Compacting context",
                TurnItem::McpToolCall(_)
                | TurnItem::DynamicToolCall(_)
                | TurnItem::Extension(_) => "Calling tool",
                _ => return,
            },
            _ => return,
        };
        if let Some(tracker) = self.tracker.upgrade() {
            tracker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set_agent_progress(&self.id, Some(activity.into()), 0, None, None);
        }
    }
}
