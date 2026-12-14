//! Workflow history cards.
//!
//! Cards are keyed by `run_id` and only accept strictly newer revisions, so a
//! delayed notification cannot roll a run back. `cleared` tombstones make a run
//! disappear for the rest of the session even if a stale update arrives later.
//! Elapsed time for active runs is smoothed locally from `received_at`.

use super::HistoryCell;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::terminal_hyperlinks::adaptive_wrap_hyperlink_lines;
use crate::terminal_hyperlinks::prefix_hyperlink_lines;
use crate::terminal_hyperlinks::visible_lines;
use codex_app_server_protocol::WorkflowAgentInfo;
use codex_app_server_protocol::WorkflowPhaseInfo;
use codex_app_server_protocol::WorkflowRunSummary;
use codex_app_server_protocol::WorkflowUpdatedNotification;
use ratatui::style::Stylize;
use ratatui::text::Line;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Instant;
use tokio::sync::watch;

/// Terminal statuses are broadcast once; clients must not keep smoothing them.
pub(crate) const TERMINAL_STATUSES: [&str; 4] = ["complete", "failed", "cancelled", "interrupted"];

pub(crate) fn is_terminal_status(status: &str) -> bool {
    TERMINAL_STATUSES.contains(&status)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WorkflowCard {
    pub run_id: String,
    pub name: String,
    pub objective: String,
    pub phases: Vec<WorkflowPhaseInfo>,
    pub agents: Vec<WorkflowAgentInfo>,
    pub active_agents: u64,
    pub usage_incomplete: bool,
    pub status: String,
    pub phase: Option<String>,
    pub agents_used: u64,
    pub agents_reserved: u64,
    pub agent_budget: Option<u64>,
    pub current_agent_label: Option<String>,
    pub last_event: Option<String>,
    pub last_event_detail: Option<String>,
    pub result_summary: Option<String>,
    pub pause_message: Option<String>,
    pub degraded_fields: Vec<String>,
    pub revision: u64,
    /// Elapsed time reported by the server when this snapshot was produced.
    pub elapsed_ms: u64,
    /// Local receive time used to smooth active-run elapsed time.
    pub received_at: Instant,
}

impl WorkflowCard {
    pub(crate) fn from_notification(
        notification: &WorkflowUpdatedNotification,
        received_at: Instant,
    ) -> Self {
        Self {
            run_id: notification.run_id.clone(),
            name: notification.name.clone(),
            objective: notification.objective.clone(),
            phases: notification.phases.clone(),
            agents: notification.agents.clone(),
            active_agents: notification.active_agents,
            usage_incomplete: notification.agent_usage_incomplete,
            status: notification.status.clone(),
            phase: notification.current_phase.clone(),
            agents_used: notification.agents_used,
            agents_reserved: notification.agents_reserved,
            agent_budget: notification.agent_budget,
            current_agent_label: notification.current_agent_label.clone(),
            last_event: notification.last_event.clone(),
            last_event_detail: notification.last_event_detail.clone(),
            result_summary: notification.result_summary.clone(),
            pause_message: notification.pause_message.clone(),
            degraded_fields: notification.degraded_fields.clone(),
            revision: notification.revision,
            elapsed_ms: notification.elapsed_ms,
            received_at,
        }
    }

    pub(crate) fn from_summary(summary: &WorkflowRunSummary, received_at: Instant) -> Self {
        let elapsed_ms = summary
            .updated_at_ms
            .saturating_sub(summary.started_at_ms)
            .max(0) as u64;
        Self {
            run_id: summary.run_id.clone(),
            name: summary.name.clone(),
            objective: String::new(),
            phases: Vec::new(),
            agents: Vec::new(),
            active_agents: 0,
            usage_incomplete: false,
            status: summary.status.clone(),
            phase: summary.phase.clone(),
            agents_used: u64::from(summary.agent_count),
            agents_reserved: 0,
            agent_budget: None,
            current_agent_label: None,
            last_event: None,
            last_event_detail: None,
            result_summary: None,
            pause_message: None,
            degraded_fields: summary.degraded_fields.clone(),
            revision: 0,
            elapsed_ms,
            received_at,
        }
    }

    pub(crate) fn is_terminal(&self) -> bool {
        is_terminal_status(&self.status)
    }

    /// Active runs advance locally; terminal runs stay frozen at the server value.
    pub(crate) fn smoothed_elapsed_ms(&self, now: Instant) -> u64 {
        if self.status != "active" {
            return self.elapsed_ms;
        }
        self.elapsed_ms
            .saturating_add(now.saturating_duration_since(self.received_at).as_millis() as u64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkflowCardChange {
    /// The card was created or replaced by a newer revision.
    Applied,
    /// The revision was not strictly newer than the last applied one.
    Duplicate,
    /// The run was cleared; the update was ignored.
    Cleared,
}

#[derive(Debug, Default)]
pub(crate) struct WorkflowCardStore {
    thread_id: String,
    pub(crate) hydrated_thread: Option<codex_protocol::ThreadId>,
    pub(crate) names: Vec<String>,
    dashboard: Option<watch::Sender<Vec<WorkflowCard>>>,
    cards: BTreeMap<String, WorkflowCard>,
    revisions: BTreeMap<String, u64>,
    cleared: BTreeSet<String>,
}

impl WorkflowCardStore {
    pub(crate) fn belongs_to(&self, thread_id: codex_protocol::ThreadId) -> bool {
        self.thread_id == thread_id.to_string()
    }

    pub(crate) fn select_thread(&mut self, thread_id: &str) {
        if self.thread_id != thread_id {
            *self = Self {
                thread_id: thread_id.to_string(),
                ..Self::default()
            };
        }
    }

    pub(crate) fn subscribe(&mut self) -> watch::Receiver<Vec<WorkflowCard>> {
        // The dashboard and its child pager must keep receiving the same updates.
        if let Some(sender) = &self.dashboard {
            return sender.subscribe();
        }
        let (sender, receiver) = watch::channel(self.cards.values().rev().cloned().collect());
        self.dashboard = Some(sender);
        receiver
    }

    fn publish(&mut self) {
        if let Some(sender) = &self.dashboard {
            if sender.is_closed() {
                self.dashboard = None;
            } else {
                sender.send_replace(self.cards.values().rev().cloned().collect());
            }
        }
    }

    pub(crate) fn apply_update(
        &mut self,
        notification: &WorkflowUpdatedNotification,
        now: Instant,
    ) -> WorkflowCardChange {
        if self.cleared.contains(&notification.run_id) {
            return WorkflowCardChange::Cleared;
        }
        if let Some(seen) = self.revisions.get(&notification.run_id)
            && notification.revision <= *seen
        {
            return WorkflowCardChange::Duplicate;
        }
        self.revisions
            .insert(notification.run_id.clone(), notification.revision);
        self.cards.insert(
            notification.run_id.clone(),
            WorkflowCard::from_notification(notification, now),
        );
        self.publish();
        WorkflowCardChange::Applied
    }

    /// List responses fill gaps but never overwrite a richer live notification.
    pub(crate) fn apply_summaries(&mut self, runs: &[WorkflowRunSummary], now: Instant) {
        for summary in runs {
            if self.cleared.contains(&summary.run_id) || self.cards.contains_key(&summary.run_id) {
                continue;
            }
            self.cards.insert(
                summary.run_id.clone(),
                WorkflowCard::from_summary(summary, now),
            );
        }
        self.publish();
    }

    /// Cleared tombstones come from persisted run metadata, not from
    /// `workflow/updated`; the transport for that marker is still pending.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "cleared markers are not yet delivered by workflow/updated"
        )
    )]
    pub(crate) fn clear(&mut self, run_id: &str) -> bool {
        self.cleared.insert(run_id.to_string());
        self.revisions.remove(run_id);
        let removed = self.cards.remove(run_id).is_some();
        if removed {
            self.publish();
        }
        removed
    }

    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "cleared markers are not yet delivered by workflow/updated"
        )
    )]
    pub(crate) fn is_cleared(&self, run_id: &str) -> bool {
        self.cleared.contains(run_id)
    }

    pub(crate) fn cards(&self) -> Vec<&WorkflowCard> {
        self.cards.values().collect()
    }

    pub(crate) fn card(&self, run_id: &str) -> Option<&WorkflowCard> {
        self.cards.get(run_id)
    }

    pub(crate) fn active_cards(&self) -> Vec<&WorkflowCard> {
        self.cards
            .values()
            .filter(|card| !card.is_terminal())
            .collect()
    }

    /// Used when a control command omits `run_id`.
    pub(crate) fn unique_active_run_id(&self) -> Option<&str> {
        let mut active = self.active_cards();
        if active.len() == 1 {
            active.pop().map(|card| card.run_id.as_str())
        } else {
            None
        }
    }
}

pub(crate) fn workflow_agent_row(a: &WorkflowAgentInfo) -> HyperlinkLine {
    let context = match (a.context_tokens, a.context_window) {
        (Some(used), Some(window)) if window > 0 => format!(
            " · ctx {used}/{window} ({}%)",
            used.saturating_mul(100) / window
        ),
        (Some(used), _) => format!(" · ctx {used}"),
        _ => String::new(),
    };
    let activity = a
        .activity
        .as_deref()
        .map_or_else(String::new, |text| format!(" · {text}"));
    let (symbol, status) = crate::app::workflow_agent_status(&a.state);
    let mut row = HyperlinkLine::from(format!("{symbol} "));
    crate::multi_agents::append_named_agent(&mut row, &a.agent_id, &a.label);
    row.line.push_span(format!("  {status}"));
    row.line.push_span(
        format!(
            " · {} · {} tokens · {:.1}s{context}{activity}",
            a.model.as_deref().unwrap_or("default"),
            a.tokens_used,
            a.duration_ms as f64 / 1000.0
        )
        .dim(),
    );
    row
}

fn text_lines(text: String) -> impl Iterator<Item = HyperlinkLine> {
    text.lines()
        .map(|line| HyperlinkLine::from(line.to_string()))
        .collect::<Vec<_>>()
        .into_iter()
}

/// Compact rendering for transcript updates and the bare `/workflow` overview.
fn card_lines(card: &WorkflowCard, now: Instant, include_agents: bool) -> Vec<HyperlinkLine> {
    let phase = card.phase.as_deref().unwrap_or("-");
    let budget = card
        .agent_budget
        .map(|budget| format!("/{budget}"))
        .unwrap_or_default();
    let mut lines = vec![HyperlinkLine::from(format!(
        "workflow {} {} [{}] phase={} agents={}{} elapsed={}s",
        card.run_id,
        card.name,
        card.status,
        phase,
        card.agents_used,
        budget,
        card.smoothed_elapsed_ms(now) / 1_000
    ))];
    if include_agents {
        let recent = card.agents.iter().rev().take(3);
        if let Some(label) = &card.current_agent_label
            && !recent.clone().any(|agent| &agent.label == label)
        {
            lines.extend(text_lines(format!("  agent: {label}")));
        }
        lines.extend(prefix_hyperlink_lines(
            recent.rev().map(workflow_agent_row).collect(),
            "    ".into(),
            "    ".into(),
        ));
    }
    if let Some(event) = &card.last_event {
        let detail = card
            .last_event_detail
            .as_ref()
            .map(|detail| format!(" ({detail})"))
            .unwrap_or_default();
        lines.extend(text_lines(format!("  event: {event}{detail}")));
    }
    if let Some(message) = &card.pause_message {
        lines.extend(text_lines(format!("  paused: {message}")));
    }
    if let Some(summary) = &card.result_summary {
        lines.extend(text_lines(format!("  result: {summary}")));
    }
    if !card.degraded_fields.is_empty() {
        lines.extend(text_lines(format!(
            "  degraded: {}",
            card.degraded_fields.join(", ")
        )));
    }
    lines
}

fn dashboard_lines(cards: &[&WorkflowCard], now: Instant) -> Vec<HyperlinkLine> {
    if cards.is_empty() {
        return vec!["No workflow runs for this thread.".into()];
    }
    let mut lines = vec![HyperlinkLine::from(format!(
        "Workflow runs ({}):",
        cards.len()
    ))];
    for card in cards {
        lines.extend(prefix_hyperlink_lines(
            card_lines(card, now, /*include_agents*/ true),
            "  ".into(),
            "  ".into(),
        ));
    }
    lines
}

#[derive(Debug, Clone)]
pub(crate) struct WorkflowHistoryCell {
    pub(crate) run_id: Option<String>,
    lines: Vec<HyperlinkLine>,
}

impl WorkflowHistoryCell {
    pub(crate) fn from_strings(lines: Vec<String>) -> Self {
        Self {
            run_id: None,
            lines: lines.into_iter().flat_map(text_lines).collect(),
        }
    }

    pub(crate) fn from_card(card: &WorkflowCard, now: Instant) -> Self {
        Self {
            run_id: Some(card.run_id.clone()),
            lines: card_lines(card, now, /*include_agents*/ true),
        }
    }

    /// The command center renders the selected phase's agents separately.
    pub(crate) fn run_summary(card: &WorkflowCard, now: Instant) -> Self {
        Self {
            run_id: Some(card.run_id.clone()),
            lines: card_lines(card, now, /*include_agents*/ false),
        }
    }

    pub(crate) fn dashboard(cards: &[&WorkflowCard], now: Instant, names: &[String]) -> Self {
        let mut lines = dashboard_lines(cards, now);
        if !names.is_empty() {
            lines.push(format!("Saved workflows: {}", names.join(", ")).into());
        }
        lines.push("Use /workflow <name> [args] to start, or /workflows to browse runs.".into());
        Self {
            run_id: None,
            lines,
        }
    }
}

impl HistoryCell for WorkflowHistoryCell {
    fn display_lines(&self, width: u16) -> Vec<Line<'static>> {
        visible_lines(self.display_hyperlink_lines(width))
    }

    fn display_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        adaptive_wrap_hyperlink_lines(
            &self.lines,
            crate::wrapping::RtOptions::new(usize::from(width.max(1))),
        )
    }

    fn transcript_hyperlink_lines(&self, width: u16) -> Vec<HyperlinkLine> {
        self.display_hyperlink_lines(width)
    }

    fn raw_lines(&self) -> Vec<Line<'static>> {
        visible_lines(self.lines.clone())
    }
}

#[cfg(test)]
#[path = "workflow_tests.rs"]
mod tests;
