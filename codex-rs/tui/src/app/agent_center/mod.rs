//! Status filters and viewport state survive refreshes of the shared task projection.

mod dot_rows;
mod workflow_rows;
pub(in crate::app) use dot_rows::DotRow;
pub(super) use workflow_rows::WorkflowRow;
mod hints;
mod input;
mod navigation;
mod render;
mod rows;

use super::*;
pub(super) use navigation::SectionDirection;

// Counts and filtering use the same status groups.
pub(super) const TASK_FILTERS: &[(&str, Option<AgentsOverviewGroup>)] = &[
    ("All", None),
    ("Needs you", Some(AgentsOverviewGroup::NeedsYou)),
    ("Working", Some(AgentsOverviewGroup::Working)),
    ("Ready", Some(AgentsOverviewGroup::Ready)),
    ("Inactive", Some(AgentsOverviewGroup::Finished)),
];

pub(super) const WORKFLOW_FILTER: usize = TASK_FILTERS.len();

impl AgentsOverviewView {
    fn filter_count(&self) -> usize {
        TASK_FILTERS.len() + usize::from(self.workflows_enabled)
    }

    pub(in crate::app::agents_overview_view) fn selectable_indices(&self) -> Vec<usize> {
        let mut indices = self.visible_indices();
        {
            let state = self.state();
            let query = state.search.to_lowercase();
            indices.splice(..0, self.workflow_indices(&state, &query));
            if state.status_filter == 0 {
                indices.splice(..0, self.dot_indices(&query));
            }
        }
        if self.state().more_available() {
            indices.push(usize::MAX);
        }
        indices
    }

    pub(in crate::app::agents_overview_view) fn reconcile_command_center_selection(&mut self) {
        let visible = self.selectable_indices();
        if !visible.contains(&self.selected) {
            self.selected = visible.first().copied().unwrap_or(usize::MAX);
            self.state().show_more_selected = false;
        }
    }
}
