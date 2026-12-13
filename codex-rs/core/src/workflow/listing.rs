//! Compact catalog injected into the workflow tool description.
use super::registry::WorkflowListing;

/// Per-entry cap on description and when_to_use combined.
/// The script body is loaded on launch, so the listing stays terse.
const MAX_LISTING_COMBINED_BYTES: usize = 400;
const MIN_FIELD_BYTES: usize = 20;

pub(crate) const WORKFLOW_LISTING_HEADER: &str = "The following workflows are available:\n\n";

pub(crate) fn format_workflow_listing(workflows: &[WorkflowListing]) -> Option<String> {
    if workflows.is_empty() {
        return None;
    }
    let mut body = String::from(WORKFLOW_LISTING_HEADER);
    for (i, workflow) in workflows.iter().enumerate() {
        if i > 0 {
            body.push('\n');
        }
        body.push_str(&format_entry(workflow));
    }
    Some(body)
}

fn format_entry(workflow: &WorkflowListing) -> String {
    let (desc_budget, wtu_budget) = field_budgets(workflow);
    let desc = truncate_utf8(&workflow.description, desc_budget);
    let mut out = format!("- {}: {desc}", workflow.name);
    if let Some(when) = workflow
        .when_to_use
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        let when = truncate_utf8(when, wtu_budget);
        out.push_str(&format!("\n  Use when: {when}"));
    }
    if let Some(path) = workflow.path.as_deref().filter(|text| !text.is_empty()) {
        out.push_str(&format!("\n  Absolute path: {path}"));
    }
    out
}

fn field_budgets(workflow: &WorkflowListing) -> (usize, usize) {
    let Some(when) = workflow
        .when_to_use
        .as_deref()
        .filter(|text| !text.is_empty())
    else {
        return (MAX_LISTING_COMBINED_BYTES, 0);
    };
    let desc_len = workflow.description.len().max(1);
    let when_len = when.len().max(1);
    let combined = desc_len + when_len;
    let desc_budget = MAX_LISTING_COMBINED_BYTES * desc_len / combined;
    let wtu_budget = MAX_LISTING_COMBINED_BYTES.saturating_sub(desc_budget);
    if desc_budget < MIN_FIELD_BYTES && wtu_budget > MIN_FIELD_BYTES {
        (
            MIN_FIELD_BYTES,
            MAX_LISTING_COMBINED_BYTES.saturating_sub(MIN_FIELD_BYTES),
        )
    } else if wtu_budget < MIN_FIELD_BYTES && desc_budget > MIN_FIELD_BYTES {
        (
            MAX_LISTING_COMBINED_BYTES.saturating_sub(MIN_FIELD_BYTES),
            MIN_FIELD_BYTES,
        )
    } else {
        (desc_budget, wtu_budget)
    }
}

/// Truncate on a UTF-8 character boundary, appending `…` when shortened.
fn truncate_utf8(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let ellipsis = "…";
    let budget = max.saturating_sub(ellipsis.len());
    let mut end = budget;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", value.get(..end).unwrap_or_default(), ellipsis)
}

#[cfg(test)]
#[path = "listing_tests.rs"]
mod tests;
