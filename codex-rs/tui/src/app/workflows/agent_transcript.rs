//! Read a workflow child without switching the active conversation or losing dashboard focus.

use super::App;
use super::AppServerSession;
use super::ClientRequest;
use super::Duration;
use super::RequestId;
use super::ThreadId;
use super::Uuid;
use crate::app_server_session::thread_items_page_params;
use crate::history_cell::WorkflowCard;
use crate::history_cell::workflow_agent_row;
use crate::pager_overlay::Overlay;
use crate::render::renderable::Renderable;
use crate::thread_transcript::RawReasoningVisibility;
use crate::thread_transcript::thread_items_to_transcript_cells;
use crate::tui::Tui;
use codex_app_server_protocol::ThreadItemsListResponse;
use codex_app_server_protocol::WorkflowAgentInfo;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Wrap;
use tokio::sync::watch;

#[derive(Clone)]
struct AgentStatus {
    cards: watch::Receiver<Vec<WorkflowCard>>,
    run_id: String,
    agent_id: String,
}

impl AgentStatus {
    fn agent<'a>(&self, cards: &'a [WorkflowCard]) -> Option<&'a WorkflowAgentInfo> {
        cards
            .iter()
            .find(|c| c.run_id == self.run_id)?
            .agents
            .iter()
            .find(|agent| agent.agent_id == self.agent_id)
    }
}

impl Renderable for AgentStatus {
    fn desired_height(&self, _width: u16) -> u16 {
        2
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        if let Some(agent) = self.agent(&self.cards.borrow()) {
            Renderable::render(
                &Paragraph::new(workflow_agent_row(agent).line).wrap(Wrap { trim: false }),
                area,
                buf,
            );
        }
    }
}

struct Transcript(watch::Receiver<Paragraph<'static>>);

impl Renderable for Transcript {
    fn desired_height(&self, width: u16) -> u16 {
        self.0.borrow().desired_height(width)
    }

    fn render(&self, area: Rect, buf: &mut Buffer) {
        Renderable::render(&*self.0.borrow(), area, buf);
    }

    fn render_scrolled(&self, area: Rect, buf: &mut Buffer, scroll_offset: u16) -> bool {
        Renderable::render(
            &self.0.borrow().clone().scroll((scroll_offset, 0)),
            area,
            buf,
        );
        true
    }
}

impl App {
    pub(in crate::app) fn open_workflow_agent(
        &mut self,
        tui: &mut Tui,
        server: &AppServerSession,
        thread_id: ThreadId,
        run_id: &str,
        agent_id: ThreadId,
    ) {
        if self.chat_widget.thread_id() != Some(thread_id) || self.overlay.is_some() {
            return;
        }
        let status = AgentStatus {
            cards: self.workflow_cards.subscribe(),
            run_id: run_id.to_owned(),
            agent_id: agent_id.to_string(),
        };
        let Some(label) = status
            .agent(&status.cards.borrow())
            .map(|a| a.label.clone())
        else {
            return;
        };
        let (updates, transcript) = watch::channel(Paragraph::new("Loading agent transcript…"));
        let handle = server.request_handle();
        let frames = tui.frame_requester();
        let config = self.config.clone();
        let visibility = if config.show_raw_agent_reasoning {
            RawReasoningVisibility::Visible
        } else {
            RawReasoningVisibility::Hidden
        };
        let _ = tui.enter_alt_screen();
        self.overlay = Some(Overlay::new_static_with_renderables(
            vec![Box::new(status.clone()), Box::new(Transcript(transcript))],
            format!("Workflow · {label}"),
            self.keymap.pager.clone(),
        ));
        frames.schedule_frame();
        // Keep requests independent of the UI event loop. Closing the pager drops the
        // receiver and cancels both in-flight reads and the next refresh.
        tokio::spawn(async move {
            loop {
                let running = status
                    .agent(&status.cards.borrow())
                    .is_some_and(|a| a.state == "running");
                let request = ClientRequest::ThreadItemsList {
                    request_id: RequestId::String(format!("workflow-agent-{}", Uuid::new_v4())),
                    params: thread_items_page_params(agent_id, None, None, 100),
                };
                let result = tokio::select! {
                    _ = updates.closed() => return,
                    result = tokio::time::timeout(super::REQUEST_TIMEOUT, handle.request_typed::<ThreadItemsListResponse>(request)) => result,
                };
                let mut lines: Vec<Line<'static>> = Vec::new();
                match result {
                    Ok(Ok(page)) => {
                        if page.next_cursor.is_some() {
                            lines.push("Showing the latest 100 items. Return and press o for full history.".into());
                        }
                        let items = page.data.into_iter().rev().map(|entry| entry.item.payload);
                        for cell in thread_items_to_transcript_cells(
                            Some(agent_id),
                            &config.cwd,
                            items,
                            visibility,
                            Some(&config),
                        ) {
                            lines.extend(cell.raw_lines());
                        }
                        if lines.is_empty() {
                            lines.push("No agent messages yet.".into());
                        }
                    }
                    Ok(Err(error)) => {
                        lines.push(format!("Could not read agent history: {error}").into())
                    }
                    Err(_) => lines.push("Agent history request timed out.".into()),
                }
                updates.send_replace(Paragraph::new(lines).wrap(Wrap { trim: false }));
                frames.schedule_frame();
                if !running {
                    return;
                }
                tokio::select! {
                    _ = updates.closed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        });
    }
}
