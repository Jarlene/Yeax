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
    selected: usize,
    detail: Option<String>,
    phase: Option<String>,
    agent: Option<String>,
    done: bool,
    area: Cell<Rect>,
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
        Self {
            thread_id,
            tx,
            cards,
            names,
            selected: 0,
            detail,
            phase: None,
            agent: None,
            done: false,
            area: Cell::default(),
        }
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
            if cards.is_empty() && self.names.is_empty() {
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
                .chain(self.names.iter().map(|name| format!("Launch {name}")));
            lines.extend(selected_rows(rows, self.selected, height.saturating_sub(2)));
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
        let (titles, selected, agents) = roster(card, self.phase.as_deref());
        let title = titles[selected];
        let state = card
            .phases
            .iter()
            .find(|p| p.title == title)
            .map_or("", |p| p.state.as_str());
        lines.push(
            Line::from(format!(
                "Phase {}/{} · {title} {state} · {} agents",
                selected + 1,
                titles.len(),
                agents.len()
            ))
            .cyan(),
        );
        let message = card
            .pause_message
            .as_ref()
            .or(card.result_summary.as_ref())
            .or(card.last_event_detail.as_ref());
        if let Some(message) = message {
            lines.push(Line::from(message.clone()));
        }
        let rows = agents.iter().map(|a| {
            format!(
                "{} [{}] · {} · {} tokens · {:.1}s",
                a.label,
                a.state,
                a.model.as_deref().unwrap_or("default"),
                a.tokens_used,
                a.duration_ms as f64 / 1000.0
            )
        });
        let capacity = height.saturating_sub(lines.len() + 2);
        lines.extend(selected_rows(
            rows,
            agent_index(self.agent.as_deref(), &agents),
            capacity,
        ));
        let mut controls = vec!["← runs", "↑↓ phase", "tab runs", "pg↑↓ agent", "enter open"];
        if card.status == "active" {
            controls.push("p pause");
        } else if !matches!(
            card.status.as_str(),
            "complete" | "interrupted" | "budget_limited"
        ) {
            controls.push("r resume");
        }
        if !card.is_terminal() && card.status != "budget_limited" {
            controls.push("x stop");
        }
        controls.extend(["s save", "esc close"]);
        lines.push(Line::from(controls.join(" · ")).dim());
        if card.status == "budget_limited" {
            lines.push(Line::from("r resume with a higher agent budget.").yellow());
        }
        lines
    }
}

fn selected_rows(
    rows: impl Iterator<Item = String>,
    selected: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let offset = (selected + 1).saturating_sub(height);
    rows.enumerate()
        .skip(offset)
        .take(height)
        .map(|(i, row)| {
            if i == selected {
                Line::from(format!("› {row}")).cyan().bold()
            } else {
                Line::from(format!("  {row}"))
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
            MouseEventKind::ScrollUp if self.detail.is_some() && row > 2 => KeyCode::PageUp,
            MouseEventKind::ScrollDown if self.detail.is_some() && row > 2 => KeyCode::PageDown,
            MouseEventKind::ScrollUp => KeyCode::Up,
            MouseEventKind::ScrollDown => KeyCode::Down,
            MouseEventKind::Down(MouseButton::Left) => {
                let cards = self.cards.borrow();
                if let Some(card) = cards
                    .iter()
                    .find(|c| Some(&c.run_id) == self.detail.as_ref())
                {
                    let (_, _, agents) = roster(card, self.phase.as_deref());
                    let top = 3 + usize::from(
                        card.pause_message.is_some()
                            || card.result_summary.is_some()
                            || card.last_event_detail.is_some(),
                    );
                    if row < top {
                        return true;
                    }
                    let selected = agent_index(self.agent.as_deref(), &agents);
                    let i =
                        (selected + 1).saturating_sub(height.saturating_sub(top + 2)) + row - top;
                    if i >= agents.len() || row >= height.saturating_sub(2) {
                        return true;
                    }
                    self.agent = Some(agents[i].agent_id.clone());
                } else {
                    if row == 0 || row >= height.saturating_sub(1) {
                        return true;
                    }
                    let i = (self.selected + 1).saturating_sub(height.saturating_sub(2)) + row - 1;
                    if i >= cards.len() + self.names.len() {
                        return true;
                    }
                    self.selected = i;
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
                    cards.get(self.selected)
                } else {
                    None
                }
            })
        else {
            if up {
                self.selected = self.selected.saturating_sub(1);
            }
            if down {
                self.selected =
                    (self.selected + 1).min((cards.len() + self.names.len()).saturating_sub(1));
            }
            if matches!(key.code, KeyCode::Enter | KeyCode::Right) {
                if let Some(card) = cards.get(self.selected) {
                    self.detail = Some(card.run_id.clone());
                } else if let Some(name) = self.names.get(self.selected.saturating_sub(cards.len()))
                {
                    self.tx
                        .send(AppEvent::WorkflowDraft(format!("/workflow {name} ")));
                    self.done = true;
                }
            }
            return;
        };
        let (titles, selected, agents) = roster(card, self.phase.as_deref());
        let run_id = Some(card.run_id.clone());
        let command = match key.code {
            KeyCode::Tab | KeyCode::BackTab if cards.len() > 1 => {
                let current = cards
                    .iter()
                    .position(|c| c.run_id == card.run_id)
                    .unwrap_or_default();
                self.selected = if key.code == KeyCode::Tab {
                    (current + 1) % cards.len()
                } else {
                    (current + cards.len() - 1) % cards.len()
                };
                self.detail = Some(cards[self.selected].run_id.clone());
                self.phase = None;
                self.agent = None;
                return;
            }
            KeyCode::Left => {
                self.selected = cards
                    .iter()
                    .position(|c| c.run_id == card.run_id)
                    .unwrap_or_default();
                self.detail = None;
                self.phase = None;
                self.agent = None;
                return;
            }
            _ if up || down => {
                let next = if up {
                    selected.saturating_sub(1)
                } else {
                    (selected + 1).min(titles.len() - 1)
                };
                self.phase = Some(titles[next].to_owned());
                self.agent = None;
                return;
            }
            KeyCode::Home => {
                self.phase = None;
                self.agent = None;
                return;
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::PageUp | KeyCode::PageDown
                if !agents.is_empty() =>
            {
                let i = agent_index(self.agent.as_deref(), &agents);
                let next = if matches!(key.code, KeyCode::Tab | KeyCode::PageDown) {
                    (i + 1) % agents.len()
                } else {
                    (i + agents.len() - 1) % agents.len()
                };
                self.agent = Some(agents[next].agent_id.clone());
                return;
            }
            KeyCode::Enter => {
                if let Some(agent) = agents.get(agent_index(self.agent.as_deref(), &agents))
                    && let Ok(id) = ThreadId::from_string(&agent.agent_id)
                {
                    self.tx.send(AppEvent::SelectAgentThread(id));
                    self.done = true;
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
            KeyCode::Char('r')
                if !matches!(
                    card.status.as_str(),
                    "active" | "complete" | "interrupted" | "budget_limited"
                ) =>
            {
                WorkflowCommand::Resume {
                    run_id,
                    agent_budget: None,
                }
            }
            KeyCode::Char('x') if !card.is_terminal() && card.status != "budget_limited" => {
                WorkflowCommand::Stop { run_id }
            }
            KeyCode::Char('s') => {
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
        assert!(render(&dashboard).contains("review-child [running] · test-model · 17 tokens"));
        assert!(!render(&dashboard).contains("plan-child"));
        let mut newer = card.clone();
        newer.run_id = "run-2".into();
        newer.name = "second".into();
        updates.send_replace(vec![newer, card.clone()]);
        assert!(render(&dashboard).contains("research [active]"));
        dashboard.handle_key_event(KeyCode::Tab.into());
        assert!(render(&dashboard).contains("second [active]"));
        dashboard.handle_key_event(KeyCode::BackTab.into());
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
        dashboard.handle_key_event(KeyCode::Enter.into());
        assert!(matches!(rx.try_recv().unwrap(),AppEvent::SelectAgentThread(id) if id==child));
        assert!(dashboard.is_complete());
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
