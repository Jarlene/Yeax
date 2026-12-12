use super::*;

fn listing(
    name: &str,
    description: &str,
    when_to_use: Option<&str>,
    source: &'static str,
    path: Option<&str>,
) -> WorkflowListing {
    WorkflowListing {
        name: name.to_string(),
        description: description.to_string(),
        when_to_use: when_to_use.map(str::to_string),
        scope: source,
        shadowed_by: None,
        path: path.map(str::to_string),
    }
}

#[test]
fn empty_catalog_is_none() {
    assert!(format_workflow_listing(&[]).is_none());
}

#[test]
fn builtin_includes_when_to_use_and_path() {
    let text = format_workflow_listing(&[listing(
        "deep-research",
        "Research a query with citations.",
        Some("Compare or research a question that needs sourced claims"),
        "builtin",
        Some("/src/session/workflows/deep_research.rhai"),
    )])
    .unwrap();
    assert!(text.contains("- deep-research: Research a query with citations."));
    assert!(text.contains("  Use when: Compare or research a question that needs sourced claims"));
    assert!(!text.contains("Source:"));
    assert!(text.contains("  Absolute path: /src/session/workflows/deep_research.rhai"));
}

#[test]
fn file_backed_entry_includes_when_to_use_and_path() {
    let text = format_workflow_listing(&[listing(
        "review-pr",
        "Review a GitHub PR and post findings.",
        Some("Review a pull request"),
        "user",
        Some("/Users/dev/.codex/workflows/review-pr.rhai"),
    )])
    .unwrap();
    assert!(text.contains("- review-pr: Review a GitHub PR and post findings."));
    assert!(text.contains("  Use when: Review a pull request"));
    assert!(!text.contains("Source:"));
    assert!(text.contains("  Absolute path: /Users/dev/.codex/workflows/review-pr.rhai"));
}

#[test]
fn long_descriptions_leave_space_for_when_to_use_and_respect_utf8() {
    let entry = listing(
        "probe",
        &"工作流".repeat(200),
        Some("reviews"),
        "user",
        None,
    );
    let summary = format_entry(&entry);
    assert!(summary.contains("…\n  Use when: reviews"));
    assert!(summary.len() <= MAX_LISTING_COMBINED_BYTES + 32);
}
