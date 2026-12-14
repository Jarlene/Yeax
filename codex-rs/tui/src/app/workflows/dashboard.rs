//! Live run list, phase rail and child-thread navigator for /workflows.
use super::WorkflowCommand;
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::CancellationEvent;
use crate::history_cell::WorkflowCard;
use crate::render::renderable::Renderable;
use codex_app_server_protocol::WorkflowAgentInfo;
use codex_protocol::ThreadId;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use std::cell::Cell;
use std::time::Instant;
use tokio::sync::watch;

pub(super) struct Dashboard {
    thread_id: ThreadId,
    tx: AppEventSender,
    cards: watch::Receiver<Vec<WorkflowCard>>,
    names: Vec<String>,
    standalone: Vec<(ThreadId, String)>,
    selected: usize,
    selected_run: Option<String>,
    selected_name: Option<String>,
    last_click: Option<(String, Instant)>,
    detail: Option<String>,
    selection: PhaseSelection,
    done: bool,
    area: Cell<Rect>,
}

fn can_resume(status: &str) -> bool {
    matches!(
        status,
        "user_paused"
            | "back_off_paused"
            | "no_progress_paused"
            | "infra_paused"
            | "blocked"
            | "failed"
            | "cancelled"
    )
}

fn phases(card: &WorkflowCard) -> Vec<&str> {
    let mut titles = vec!["All phases"];
    for title in card
        .phases
        .iter()
        .map(|p| p.title.as_str())
        .chain(card.phase.as_deref())
        .chain(card.agents.iter().filter_map(|a| a.phase.as_deref()))
    {
        if !titles.contains(&title) {
            titles.push(title);
        }
    }
    titles
}

fn roster<'a>(
    card: &'a WorkflowCard,
    phase: Option<&str>,
) -> (Vec<&'a str>, usize, Vec<&'a WorkflowAgentInfo>) {
    let titles = phases(card);
    let active = card
        .agents
        .iter()
        .find(|a| a.state == "running")
        .and_then(|a| a.phase.as_deref())
        .or(card.phase.as_deref());
    let selected = phase
        .and_then(|phase| titles.iter().position(|title| *title == phase))
        .or_else(|| titles.iter().position(|title| Some(*title) == active))
        .unwrap_or(0)
        .min(titles.len() - 1);
    let agents = card
        .agents
        .iter()
        .filter(|a| selected == 0 || a.phase.as_deref() == Some(titles[selected]))
        .collect();
    (titles, selected, agents)
}

fn agent_index(selected: Option<&str>, agents: &[&WorkflowAgentInfo]) -> usize {
    selected
        .and_then(|id| agents.iter().position(|a| a.agent_id == id))
        .or_else(|| agents.iter().rposition(|agent| agent.state == "running"))
        .unwrap_or(agents.len().saturating_sub(1))
        .min(agents.len().saturating_sub(1))
}

#[derive(Default)]
pub(in crate::app) struct PhaseSelection {
    phase: Option<String>,
    agent: Option<String>,
}

fn phase_height(height: usize, phases: usize, agents: usize) -> usize {
    phases.min(height.saturating_sub(agents.clamp(1, 3).min(height / 2)))
}

impl PhaseSelection {
    pub(in crate::app) fn navigate(&mut self, card: &WorkflowCard, key: KeyCode) -> bool {
        let (titles, selected, agents) = roster(card, self.phase.as_deref());
        match key {
            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k') => {
                let next = if matches!(key, KeyCode::Up | KeyCode::Char('k')) {
                    selected.saturating_sub(1)
                } else {
                    (selected + 1).min(titles.len() - 1)
                };
                self.phase = Some(titles[next].to_owned());
                self.agent = None;
            }
            KeyCode::Home => *self = Self::default(),
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Tab | KeyCode::BackTab
                if !agents.is_empty() =>
            {
                let i = agent_index(self.agent.as_deref(), &agents);
                let next = if matches!(key, KeyCode::Tab | KeyCode::PageDown) {
                    (i + 1) % agents.len()
                } else {
                    (i + agents.len() - 1) % agents.len()
                };
                self.agent = Some(agents[next].agent_id.clone());
            }
            _ => return false,
        }
        true
    }

    pub(in crate::app) fn thread(&self, card: &WorkflowCard) -> Option<ThreadId> {
        let (_, _, agents) = roster(card, self.phase.as_deref());
        ThreadId::from_string(
            &agents
                .get(agent_index(self.agent.as_deref(), &agents))?
                .agent_id,
        )
        .ok()
    }

    pub(in crate::app) fn lines(&self, card: &WorkflowCard, height: usize) -> Vec<Line<'static>> {
        let (titles, selected, agents) = roster(card, self.phase.as_deref());
        let count = phase_height(height, titles.len(), agents.len());
        let phases = titles.iter().enumerate().map(|(index, &title)| {
            let state = card
                .phases
                .iter()
                .find(|p| p.title == title)
                .map(|p| p.state.as_str());
            let total = if index == 0 {
                card.agents.len()
            } else {
                card.agents
                    .iter()
                    .filter(|a| a.phase.as_deref() == Some(title))
                    .count()
            };
            let mut line = Line::from(format!("{title} ({total})"));
            if let Some(state) = state {
                line.push_span(format!(" · {state}").dim());
            }
            line
        });
        let mut lines = selected_rows(phases, selected, count);
        if agents.is_empty() && count < height {
            lines.push(Line::from("  No subagents").dim());
        }
        lines.extend(selected_rows(
            agents
                .iter()
                .map(|agent| crate::history_cell::workflow_agent_row(agent).line),
            agent_index(self.agent.as_deref(), &agents),
            height - count,
        ));
        lines
    }
}

impl Dashboard {
    pub(super) fn new(
        thread_id: ThreadId,
        tx: AppEventSender,
        cards: watch::Receiver<Vec<WorkflowCard>>,
        names: Vec<String>,
    ) -> Self {
        let detail = match &**cards.borrow() {
            [one] => Some(one.run_id.clone()),
            _ => None,
        };
        let selected_run = cards.borrow().first().map(|card| card.run_id.clone());
        let selected_name = if selected_run.is_none() {
            names.first().cloned()
        } else {
            None
        };
        Self {
            standalone: Vec::new(),
            selected_run,
            selected_name,
            last_click: None,
            thread_id,
            tx,
            cards,
            names,
            selected: 0,
            detail,
            selection: PhaseSelection::default(),
            done: false,
            area: Cell::default(),
        }
    }
    pub(super) fn with_threads(mut self, threads: Vec<(ThreadId, String)>) -> Self {
        if !threads.is_empty() {
            self.detail = None;
        }
        self.standalone = threads;
        self
    }

    fn option_key(&self, index: usize) -> Option<String> {
        self.names.get(index).cloned().or_else(|| {
            self.standalone
                .get(index.checked_sub(self.names.len())?)
                .map(|(id, _)| format!("thread:{id}"))
        })
    }

    pub(super) fn focus(mut self, run_id: String) -> Self {
        self.detail = Some(run_id);
        self
    }

    fn selected_index(&self, cards: &[WorkflowCard]) -> usize {
        cards
            .iter()
            .position(|card| Some(&card.run_id) == self.selected_run.as_ref())
            .or_else(|| {
                self.selected_name
                    .as_ref()
                    .and_then(|name| {
                        (0..self.names.len() + self.standalone.len())
                            .find(|&index| self.option_key(index).as_ref() == Some(name))
                    })
                    .map(|index| cards.len() + index)
            })
            .unwrap_or_default()
    }

    fn lines(&self, height: usize) -> Vec<Line<'static>> {
        let cards = self.cards.borrow();
        let mut lines = Vec::new();
        let Some(card) = cards
            .iter()
            .find(|card| Some(&card.run_id) == self.detail.as_ref())
        else {
            lines.push(
                Line::from(format!(
                    "Workflows · {} runs · {} saved",
                    cards.len(),
                    self.names.len()
                ))
                .bold(),
            );
            if cards.is_empty() && self.names.is_empty() && self.standalone.is_empty() {
                lines.push(Line::from("No runs or saved workflows.").dim());
            }
            let rows = cards
                .iter()
                .map(|c| {
                    format!(
                        "{} [{}] · {} · {} agents",
                        c.name,
                        c.status,
                        c.phase.as_deref().unwrap_or("-"),
                        c.agents_used
                    )
                })
                .chain(self.names.iter().map(|name| format!("Launch {name}")))
                .chain(
                    self.standalone
                        .iter()
                        .map(|(_, label)| format!("Agent · {label}")),
                );
            lines.extend(selected_rows(
                rows.map(Line::from),
                self.selected_index(&cards),
                height.saturating_sub(2),
            ));
            lines.push(Line::from("↑↓ select · enter details / edit launch · esc close").dim());
            return lines;
        };
        lines.push(
            Line::from(format!(
                "{} [{}] · {}s · {} running · {} used + {} reserved / {}{}",
                card.name,
                card.status,
                card.smoothed_elapsed_ms(Instant::now()) / 1000,
                card.active_agents,
                card.agents_used,
                card.agents_reserved,
                card.agent_budget
                    .map_or_else(|| "∞".into(), |v| v.to_string()),
                if card.usage_incomplete {
                    " (partial)"
                } else {
                    ""
                }
            ))
            .bold(),
        );
        lines.push(Line::from(card.objective.clone()).dim());
        let message = card
            .pause_message
            .as_ref()
            .or(card.result_summary.as_ref())
            .or(card.last_event_detail.as_ref());
        if let Some(message) = message {
            lines.push(Line::from(message.clone()));
        }
        let capacity =
            height.saturating_sub(lines.len() + 1 + usize::from(card.status == "budget_limited"));
        lines.extend(self.selection.lines(card, capacity));
        let mut controls = vec![
            "← runs",
            "↑↓ phase",
            "pg↑↓ agent",
            "enter switch",
            "v preview",
        ];
        if card.status == "active" {
            controls.push("p pause");
        } else if can_resume(&card.status) {
            controls.push("r resume");
        }
        if !card.is_terminal() && card.status != "budget_limited" {
            controls.push("x stop");
        }
        if !self.names.contains(&card.name) {
            controls.push("s save");
        }
        controls.push("esc close");
        lines.push(Line::from(controls.join(" · ")).dim());
        if card.status == "budget_limited" {
            lines.push(Line::from("r resume with a higher agent budget.").yellow());
        }
        lines
    }
}

fn selected_rows(
    rows: impl Iterator<Item = Line<'static>>,
    selected: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let offset = (selected + 1).saturating_sub(height);
    rows.enumerate()
        .skip(offset)
        .take(height)
        .map(|(i, mut row)| {
            if i == selected {
                row.spans.insert(0, "› ".into());
                row.cyan().bold()
            } else {
                row.spans.insert(0, "  ".into());
                row
            }
        })
        .collect()
}

impl Renderable for Dashboard {
    fn desired_height(&self, _width: u16) -> u16 {
        14
    }
    fn render(&self, area: Rect, buf: &mut Buffer) {
        self.area.set(area);
        Paragraph::new(self.lines(usize::from(area.height))).render(area, buf);
    }
}

impl BottomPaneView for Dashboard {
    fn next_frame_delay(&self) -> Option<std::time::Duration> {
        self.cards
            .borrow()
            .iter()
            .any(|c| c.status == "active")
            .then_some(std::time::Duration::from_secs(1))
    }

    fn handle_mouse_event(&mut self, event: MouseEvent) -> bool {
        let area = self.area.get();
        if !area.contains((event.column, event.row).into()) {
            return false;
        }
        let row = usize::from(event.row - area.top());
        let height = usize::from(area.height);
        let key = match event.kind {
            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::Down(MouseButton::Left) => {
                let cards = self.cards.borrow();
                let scroll = match event.kind {
                    MouseEventKind::ScrollUp => Some(KeyCode::Up),
                    MouseEventKind::ScrollDown => Some(KeyCode::Down),
                    _ => None,
                };
                if let Some(card) = cards
                    .iter()
                    .find(|c| Some(&c.run_id) == self.detail.as_ref())
                {
                    let top = 2 + usize::from(
                        card.pause_message.is_some()
                            || card.result_summary.is_some()
                            || card.last_event_detail.is_some(),
                    );
                    let capacity = height
                        .saturating_sub(top + 1 + usize::from(card.status == "budget_limited"));
                    let (titles, selected, agents) = roster(card, self.selection.phase.as_deref());
                    let count = phase_height(capacity, titles.len(), agents.len());
                    if let Some(direction) = scroll {
                        let key = if row < top + count {
                            direction
                        } else if direction == KeyCode::Up {
                            KeyCode::PageUp
                        } else {
                            KeyCode::PageDown
                        };
                        self.selection.navigate(card, key);
                        return true;
                    }
                    if row < top || row >= top + capacity {
                        return true;
                    }
                    if row < top + count {
                        let index = (selected + 1).saturating_sub(count) + (row - top);
                        self.selection.phase = Some(titles[index].to_owned());
                        self.selection.agent = None;
                        return true;
                    }
                    let selected = agent_index(self.selection.agent.as_deref(), &agents);
                    let index =
                        (selected + 1).saturating_sub(capacity - count) + (row - top - count);
                    let Some(agent) = agents.get(index) else {
                        return true;
                    };
                    self.selection.agent = Some(agent.agent_id.clone());
                } else if let Some(direction) = scroll {
                    drop(cards);
                    self.handle_key_event(direction.into());
                    return true;
                } else {
                    if row == 0 || row >= height.saturating_sub(1) {
                        return true;
                    }
                    let i = (self.selected_index(&cards) + 1)
                        .saturating_sub(height.saturating_sub(2))
                        + row
                        - 1;
                    if i >= cards.len() + self.names.len() + self.standalone.len() {
                        return true;
                    }
                    self.selected = i;
                    self.selected_run = cards.get(i).map(|c| c.run_id.clone());
                    self.selected_name = i
                        .checked_sub(cards.len())
                        .and_then(|idx| self.option_key(idx));
                    let id = self
                        .selected_run
                        .clone()
                        .or_else(|| self.selected_name.clone())
                        .unwrap_or_default();
                    let now = Instant::now();
                    let double = self.last_click.take().is_some_and(|(prev, at)| {
                        prev == id && now.duration_since(at).as_millis() <= 500
                    });
                    if !double {
                        self.last_click = Some((id, now));
                        return true;
                    }
                }
                KeyCode::Enter
            }
            _ => return false,
        };
        self.handle_key_event(key.into());
        true
    }

    fn is_complete(&self) -> bool {
        self.done
    }
    fn on_ctrl_c(&mut self) -> CancellationEvent {
        self.done = true;
        CancellationEvent::Handled
    }
    fn handle_key_event(&mut self, key: KeyEvent) {
        if crate::key_hint::has_ctrl_or_alt(key.modifiers) {
            return;
        }
        let cards = self.cards.borrow();
        self.selected = self.selected_index(&cards);
        let up = matches!(key.code, KeyCode::Up | KeyCode::Char('k'));
        let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j'));
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'g')) {
            self.done = true;
            return;
        }
        let Some(card) = cards
            .iter()
            .find(|c| Some(&c.run_id) == self.detail.as_ref())
            .or_else(|| {
                if matches!(key.code, KeyCode::Char('p' | 'r' | 's' | 'x')) {
                    cards.get(self.selected).filter(|card| {
                        self.selected_run
                            .as_ref()
                            .is_some_and(|id| id == &card.run_id)
                    })
                } else {
                    None
                }
            })
        else {
            if up {
                self.selected = self.selected.saturating_sub(1);
            }
            if down {
                self.selected = (self.selected + 1).min(
                    (cards.len() + self.names.len() + self.standalone.len()).saturating_sub(1),
                );
            }
            self.selected_run = cards.get(self.selected).map(|c| c.run_id.clone());
            self.selected_name = self
                .selected
                .checked_sub(cards.len())
                .and_then(|idx| self.option_key(idx));
            if matches!(key.code, KeyCode::Enter | KeyCode::Right) {
                if let Some(card) = cards.get(self.selected) {
                    self.detail = Some(card.run_id.clone());
                } else if let Some(name) = self.names.get(self.selected.saturating_sub(cards.len()))
                {
                    self.tx
                        .send(AppEvent::WorkflowDraft(format!("/workflow {name} ")));
                    self.done = true;
                } else if let Some((id, _)) = self
                    .standalone
                    .get(self.selected.saturating_sub(cards.len() + self.names.len()))
                {
                    self.tx.send(AppEvent::SelectAgentThread(*id));
                    self.done = true;
                }
            }
            return;
        };
        if !(key.code == KeyCode::Tab && cards.len() > 1) && self.selection.navigate(card, key.code)
        {
            return;
        }
        let run_id = Some(card.run_id.clone());
        let command = match key.code {
            KeyCode::Left | KeyCode::Tab if key.code == KeyCode::Left || cards.len() > 1 => {
                self.selected = cards
                    .iter()
                    .position(|c| c.run_id == card.run_id)
                    .unwrap_or_default();
                self.selected_run = Some(card.run_id.clone());
                self.selected_name = None;
                self.detail = None;
                self.selection = PhaseSelection::default();
                return;
            }
            KeyCode::Enter | KeyCode::Char('o' | 'v') => {
                if let Some(id) = self.selection.thread(card) {
                    if key.code == KeyCode::Char('v') {
                        self.tx.send(AppEvent::WorkflowAgentTranscript {
                            thread_id: self.thread_id,
                            run_id: card.run_id.clone(),
                            agent_id: id,
                        });
                    } else {
                        self.tx.send(AppEvent::SelectAgentThread(id));
                        self.done = true;
                    }
                }
                return;
            }
            KeyCode::Char('p') if card.status == "active" => WorkflowCommand::Pause { run_id },
            KeyCode::Char('r') if card.status == "budget_limited" => {
                self.tx.send(AppEvent::WorkflowDraft(format!(
                    "/workflow resume {} --agent-budget ",
                    card.run_id
                )));
                self.done = true;
                return;
            }
            KeyCode::Char('r') if can_resume(&card.status) => WorkflowCommand::Resume {
                run_id,
                agent_budget: None,
            },
            KeyCode::Char('x') if !card.is_terminal() && card.status != "budget_limited" => {
                WorkflowCommand::Stop { run_id }
            }
            KeyCode::Char('s') if !self.names.contains(&card.name) => {
                self.tx.send(AppEvent::WorkflowDraft(format!(
                    "/workflow save {} {}",
                    card.name, card.run_id
                )));
                self.done = true;
                return;
            }
            _ => return,
        };
        self.tx.send(AppEvent::WorkflowCommand {
            thread_id: self.thread_id,
            command,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history_cell::WorkflowCardStore;
    use codex_app_server_protocol::WorkflowRunSummary;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn workflow_dashboard_controls_filter_phases_and_open_child_threads() {
        let (tx, mut rx) = unbounded_channel();
        let parent = ThreadId::new();
        let child = ThreadId::new();
        let mut card = WorkflowCard::from_summary(
            &WorkflowRunSummary {
                run_id: "run-1".into(),
                name: "research".into(),
                status: "active".into(),
                phase: Some("plan".into()),
                started_at_ms: 0,
                updated_at_ms: 1,
                agent_count: 2,
                script_path: String::new(),
                run_dir: String::new(),
                degraded_fields: vec![],
            },
            Instant::now(),
        );
        for (phase, state) in [("plan", "completed"), ("review", "running")] {
            card.agents.push(WorkflowAgentInfo {
                activity: Some("Reading".into()),
                context_tokens: Some(30),
                context_window: Some(100),
                agent_id: child.to_string(),
                label: format!("{phase}-child"),
                phase: Some(phase.into()),
                model: Some("test-model".into()),
                state: state.into(),
                tokens_used: 17,
                duration_ms: 2300,
            });
        }
        let (updates, cards) = watch::channel(vec![card.clone()]);
        let mut dashboard = Dashboard::new(parent, AppEventSender::new(tx), cards, vec![]);
        let render = |view: &Dashboard| {
            view.lines(14)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(render(&dashboard).contains("● review-child  Running · test-model · 17 tokens"));
        assert!(!render(&dashboard).contains("plan-child"));
        assert!(render(&dashboard).contains("ctx 30/100 (30%) · Reading"));
        assert!(render(&dashboard).contains("All phases (2)"));
        assert!(render(&dashboard).contains("plan (1)"));
        assert!(render(&dashboard).contains("› review (1)"));
        dashboard.handle_key_event(KeyCode::Up.into());
        assert!(
            dashboard
                .lines(6)
                .iter()
                .any(|line| line.to_string().contains("plan-child"))
        );
        dashboard.handle_key_event(KeyCode::Home.into());
        let mut newer = card.clone();
        newer.run_id = "run-2".into();
        newer.name = "second".into();
        updates.send_replace(vec![newer, card.clone()]);
        assert!(render(&dashboard).contains("research [active]"));
        dashboard.handle_key_event(KeyCode::Tab.into());
        assert!(dashboard.detail.is_none());
        assert!(render(&dashboard).contains("› research [active]"));
        dashboard.handle_key_event(KeyCode::Enter.into());
        assert!(render(&dashboard).contains("research [active]"));
        assert!(dashboard.next_frame_delay().is_some());
        let area = Rect::new(0, 0, 60, 14);
        dashboard.render(area, &mut Buffer::empty(area));
        assert!(dashboard.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 2,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }));
        assert!(render(&dashboard).contains("plan-child"));
        dashboard.handle_key_event(KeyCode::Char('p').into());
        assert!(
            matches!(rx.try_recv().unwrap(), AppEvent::WorkflowCommand{ thread_id,command:WorkflowCommand::Pause{run_id:Some(id)}} if thread_id==parent && id=="run-1")
        );
        card.status = "user_paused".into();
        updates.send_replace(vec![card]);
        assert!(render(&dashboard).contains("r resume"));
        assert!(dashboard.next_frame_delay().is_none());
        dashboard.handle_key_event(KeyCode::Char('v').into());
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::WorkflowAgentTranscript {thread_id, run_id, agent_id}
                if thread_id == parent && run_id == "run-1" && agent_id == child
        ));
        assert!(!dashboard.is_complete());
        assert!(render(&dashboard).contains("plan-child"));
        dashboard.handle_key_event(KeyCode::Enter.into());
        assert!(matches!(rx.try_recv().unwrap(),AppEvent::SelectAgentThread(id) if id==child));
        assert!(dashboard.is_complete());
    }

    #[test]
    fn workflow_list_tracks_run_across_insertions_and_hides_saved_actions() {
        let (tx, mut rx) = unbounded_channel();
        let card = |id: &str| {
            WorkflowCard::from_summary(
                &WorkflowRunSummary {
                    run_id: id.into(),
                    name: id.into(),
                    status: "active".into(),
                    phase: None,
                    started_at_ms: 0,
                    updated_at_ms: 1,
                    agent_count: 0,
                    script_path: String::new(),
                    run_dir: String::new(),
                    degraded_fields: vec![],
                },
                Instant::now(),
            )
        };
        let (updates, cards) = watch::channel(vec![card("a"), card("b")]);
        let mut dashboard = Dashboard::new(
            ThreadId::new(),
            AppEventSender::new(tx),
            cards,
            vec!["b".into()],
        );
        dashboard.handle_key_event(KeyCode::Down.into());
        updates.send_replace(vec![card("new"), card("a"), card("b")]);
        dashboard.handle_key_event(KeyCode::Char('p').into());
        assert!(
            matches!(rx.try_recv().unwrap(), AppEvent::WorkflowCommand {command: WorkflowCommand::Pause{run_id:Some(id)},..} if id=="b")
        );
        dashboard.handle_key_event(KeyCode::Enter.into());
        assert_eq!(dashboard.detail.as_deref(), Some("b"));
        dashboard.handle_key_event(KeyCode::Char('s').into());
        assert!(rx.try_recv().is_err());
        assert!(
            !dashboard
                .lines(14)
                .iter()
                .any(|line| line.to_string().contains("s save"))
        );
        dashboard.handle_key_event(KeyCode::Left.into());
        let area = Rect::new(0, 0, 80, 14);
        dashboard.render(area, &mut Buffer::empty(area));
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            row: 1,
            column: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        assert!(dashboard.handle_mouse_event(click));
        assert!(dashboard.detail.is_none());
        assert!(dashboard.handle_mouse_event(click));
        assert_eq!(dashboard.detail.as_deref(), Some("new"));
    }

    #[test]
    fn workflow_resume_only_accepts_known_replayable_statuses() {
        for status in [
            "user_paused",
            "back_off_paused",
            "no_progress_paused",
            "infra_paused",
            "blocked",
            "failed",
            "cancelled",
        ] {
            assert!(can_resume(status));
        }
        // Budget-limited runs require the separate editable budget command.
        for status in [
            "active",
            "complete",
            "interrupted",
            "budget_limited",
            "unknown",
        ] {
            assert!(!can_resume(status));
        }
    }

    #[test]
    fn workflow_picker_prefills_without_launching() {
        let (tx, mut rx) = unbounded_channel();
        let mut store = WorkflowCardStore::default();
        let mut view = Dashboard::new(
            ThreadId::new(),
            AppEventSender::new(tx),
            store.subscribe(),
            vec!["deep-research".into()],
        );
        view.handle_key_event(KeyCode::Enter.into());
        assert!(
            matches!(rx.try_recv().unwrap(),AppEvent::WorkflowDraft(text) if text=="/workflow deep-research ")
        );
        assert!(view.is_complete());
    }
}
