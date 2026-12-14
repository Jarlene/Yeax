//! The Workflows tab lists runs and saved scripts for the displayed conversation.
use super::*;
use crate::app::workflows::PhaseSelection;
use crate::app::workflows::WorkflowCommand;
use crate::history_cell::HistoryCell;
use crate::history_cell::WorkflowCard;
use crate::history_cell::WorkflowCardStore;
use crate::history_cell::WorkflowHistoryCell;

#[derive(Clone)]
pub(in crate::app::agents_overview_view) struct WorkflowRow {
    slot: usize,
    thread_id: ThreadId,
    card: Option<Arc<WorkflowCard>>,
    pub(super) title: String,
    pub(super) status: String,
    pub(in crate::app::agents_overview_view) group: Option<AgentsOverviewGroup>,
    search: String,
    details: Arc<WorkflowHistoryCell>,
}

impl AgentsOverviewView {
    pub(in crate::app) fn set_workflow_rows(
        &mut self,
        thread_id: ThreadId,
        store: &WorkflowCardStore,
        previous: Option<usize>,
    ) {
        self.workflows_enabled = true;
        if !store.belongs_to(thread_id) {
            return;
        }
        let mut cards = store.cards();
        cards.sort_by_key(|card| (card.is_terminal(), std::cmp::Reverse(card.received_at)));
        let mut rows = Vec::new();
        {
            let mut state = self.state();
            let mut slot = |key| {
                let next = usize::MAX / 2 - state.workflow_slots.len();
                *state.workflow_slots.entry((thread_id, key)).or_insert(next)
            };
            for card in cards {
                let group = match card.status.as_str() {
                    "active" => AgentsOverviewGroup::Working,
                    "complete" => AgentsOverviewGroup::Ready,
                    "cancelled" | "interrupted" => AgentsOverviewGroup::Finished,
                    _ => AgentsOverviewGroup::NeedsYou,
                };
                let phase = card.phase.as_deref().unwrap_or_default();
                let mut title = card.name.clone();
                if !phase.is_empty() {
                    title.push_str(&format!(" · {phase}"));
                }
                if !card.agents.is_empty() {
                    title.push_str(&format!(
                        " · {}/{} active",
                        card.active_agents,
                        card.agents.len()
                    ));
                }
                if !card.objective.is_empty() {
                    title.push_str(" · ");
                    title.push_str(card.objective.lines().next().unwrap_or_default());
                } else {
                    title.push_str(&format!(" · {}", card.run_id));
                }
                rows.push(WorkflowRow {
                    details: Arc::new(WorkflowHistoryCell::run_summary(card, Instant::now())),
                    slot: slot(Some(card.run_id.clone())),
                    thread_id,
                    card: Some(Arc::new(card.clone())),
                    search: format!(
                        "workflow {title} {} {} {}",
                        card.run_id, card.objective, card.status
                    )
                    .to_lowercase(),
                    title,
                    status: card.status.replace('_', " "),
                    group: Some(group),
                });
            }
            if !store.names.is_empty() {
                rows.push(WorkflowRow {
                    details: Arc::new(WorkflowHistoryCell::from_strings(
                        store.names.iter().map(|name| format!("/{name}")).collect(),
                    )),
                    slot: slot(None),
                    thread_id,
                    card: None,
                    title: format!("Browse workflows ({})", store.names.len()),
                    status: String::new(),
                    group: None,
                    search: format!("browse workflows {}", store.names.join(" ")).to_lowercase(),
                });
            }
        }
        self.workflow_rows = rows;
        if let Some(slot) = previous.filter(|&slot| self.workflow_row(slot).is_some()) {
            self.selected = slot;
        }
        self.reconcile_command_center_selection();
    }

    pub(in crate::app) fn disable_workflow_filter(&mut self) {
        if self.state().workflows_selected() {
            self.select_filter(0);
        }
    }

    pub(in crate::app) fn focus_workflows(&mut self) {
        if !self.workflows_enabled {
            return;
        }
        {
            let mut state = self.state();
            state.finish_search();
            state.status_filter = WORKFLOW_FILTER;
            state.scroll = 0;
            state.wheel_scrolled = false;
            state.show_more_selected = false;
        }
        self.selected = self
            .workflow_rows
            .first()
            .map_or(usize::MAX, |row| row.slot);
    }

    pub(in crate::app::agents_overview_view) fn workflow_row(
        &self,
        index: usize,
    ) -> Option<&WorkflowRow> {
        self.workflow_rows.iter().find(|row| row.slot == index)
    }

    pub(super) fn workflow_indices(
        &self,
        state: &AgentsOverviewViewState,
        query: &str,
    ) -> Vec<usize> {
        self.workflow_rows
            .iter()
            .filter(|row| {
                (state.workflows_selected()
                    || row.group.is_some_and(|group| state.includes_status(group)))
                    && row.search.contains(query)
            })
            .map(|row| row.slot)
            .collect()
    }

    pub(in crate::app::agents_overview_view) fn render_workflow_details(
        &self,
        area: Rect,
        buf: &mut Buffer,
    ) -> bool {
        let Some(row) = self.workflow_row(self.selected) else {
            return false;
        };
        let mut lines = Vec::new();
        if let Some(card) = &row.card {
            let state = self.state();
            let focus = state
                .workflow_focus
                .as_ref()
                .filter(|(slot, _)| *slot == row.slot);
            let default = PhaseSelection::default();
            let selection = focus.map_or(&default, |(_, selection)| selection);
            lines.push(Line::from("Workflow details".bold()));
            lines.push(
                Line::from(if focus.is_some() {
                    "↑↓ phase · Pg↑↓ agent · ← runs"
                } else {
                    "→ select phase · Enter open run"
                })
                .dim(),
            );
            lines.extend(selection.lines(card, usize::from(area.height).saturating_sub(2)));
        } else {
            lines.push(Line::from("Saved workflows".bold()));
            lines.push(Line::default());
        }
        if lines.len() < usize::from(area.height) {
            lines.extend(row.details.display_lines(area.width));
        }
        Paragraph::new(lines).render(area, buf);
        true
    }

    pub(super) fn workflow_detail_key(
        &self,
        state: &mut AgentsOverviewViewState,
        key: KeyEvent,
    ) -> bool {
        let Some(card) = self
            .workflow_row(self.selected)
            .and_then(|row| row.card.as_deref())
        else {
            state.workflow_focus = None;
            return false;
        };
        if state.task_actions_blocked() || !state.details_visible || !key.modifiers.is_empty() {
            state.workflow_focus = None;
            return false;
        }
        if key.code == KeyCode::Right {
            state
                .workflow_focus
                .get_or_insert_with(|| (self.selected, PhaseSelection::default()));
            return true;
        }
        let Some((_, selection)) = state
            .workflow_focus
            .as_mut()
            .filter(|(slot, _)| *slot == self.selected)
        else {
            return false;
        };
        match key.code {
            KeyCode::Left | KeyCode::Esc => {
                state.workflow_focus = None;
                true
            }
            KeyCode::Enter => {
                if let Some(id) = selection.thread(card) {
                    if !self.hosted_in_dock {
                        state.completion = Some(ViewCompletion::Accepted);
                    }
                    self.app_event_tx.send(AppEvent::SelectAgentThread(id));
                }
                true
            }
            KeyCode::Tab => {
                state.workflow_focus = None;
                false
            }
            code if selection.navigate(card, code) => true,
            KeyCode::PageUp | KeyCode::PageDown => true,
            _ => {
                state.workflow_focus = None;
                false
            }
        }
    }

    pub(in crate::app::agents_overview_view) fn activate_workflow(&self) -> bool {
        let Some(row) = self.workflow_row(self.selected) else {
            return false;
        };
        let mut state = self.state();
        if !self.hosted_in_dock {
            state.completion = Some(ViewCompletion::Accepted);
        }
        state.finish_search();
        self.app_event_tx.send(AppEvent::WorkflowCommand {
            thread_id: row.thread_id,
            command: row.card.as_ref().map_or(WorkflowCommand::Catalog, |card| {
                WorkflowCommand::Detail(card.run_id.clone())
            }),
        });
        true
    }
}
