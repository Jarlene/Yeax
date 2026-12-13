//! Workflow failures tests using the Rhai engine and a scripted host.

use serde_json::json;

use crate::workflow::testing::builtin_names;
use crate::workflow::testing::bundled_template_keys;
use crate::workflow::testing::is_valid_segment;
use crate::workflow::testing::run_script_with_mock_agents;
use crate::workflow::testing::validate_output_schema;
use crate::workflow::testing::validate_schema_text;
use crate::workflow::testing::validate_script;

const HEADER: &str = "let meta = #{ name: \"%NAME%\", description: \"d\", when_to_use: \"t\", phases: [#{ title: \"Run\", detail: \"d\" }] };\n";

fn script(body: &str) -> String {
    format!("{}{body}", HEADER.replace("%NAME%", "matrix"))
}

#[test]
fn f1_missing_name_is_rejected() {
    let error = validate_script("let meta = #{ description: \"d\" };").expect_err("meta");
    assert!(error.to_lowercase().contains("name"), "{error}");
}

#[test]
fn f2_name_with_slash_is_rejected() {
    let bad = HEADER.replace("%NAME%", "bad/name");
    assert!(validate_script(&bad).is_err());
}

#[test]
fn f3_too_many_phases_are_rejected() {
    let phases = (0..65)
        .map(|index| format!("#{{ title: \"P{index}\", detail: \"d\" }}"))
        .collect::<Vec<_>>()
        .join(", ");
    let bad = format!(
        "let meta = #{{ name: \"matrix\", description: \"d\", when_to_use: \"t\", phases: [{phases}] }};"
    );
    assert!(validate_script(&bad).is_err());
}

#[test]
fn f5_external_ref_is_rejected() {
    let schema = json!({
        "type": "object",
        "properties": { "answer": { "$ref": "https://example.com/answer.json" } }
    });
    let error = validate_output_schema(schema).expect_err("external ref");
    assert!(error.to_lowercase().contains("ref"), "{error}");
}

#[test]
fn f6_plain_text_fails_an_object_schema() {
    let schema = json!({
        "type": "object",
        "required": ["answer"],
        "properties": { "answer": { "type": "string" } }
    });
    assert!(validate_schema_text(schema, "just prose, no JSON").is_err());
}

#[tokio::test]
async fn f7_unknown_nested_workflow_fails_the_run() {
    let script = script("workflow(\"does-not-exist\");\ncomplete(#{ ok: true });");
    let report = run_script_with_mock_agents(&script, json!({}), Vec::new())
        .await
        .expect("engine run");
    assert!(!report.completed);
    let error = report.error.unwrap_or_default();
    assert!(error.contains("does-not-exist"), "{error}");
}

#[test]
fn f10_scratch_name_escape_is_rejected() {
    assert!(!is_valid_segment("../escape"));
    assert!(!is_valid_segment("nested/file"));
    assert!(is_valid_segment("report"));
}

#[test]
fn f17_schema_repair_accepts_a_valid_second_answer() {
    let schema = json!({
        "type": "object",
        "required": ["answer"],
        "properties": { "answer": { "type": "string" } }
    });
    assert!(validate_schema_text(schema.clone(), "not json").is_err());
    let validated = validate_schema_text(schema, "{\"answer\":\"fixed\"}").expect("second answer");
    assert_eq!(validated["answer"], json!("fixed"));
}

#[test]
fn f18_two_invalid_answers_keep_failing() {
    let schema = json!({
        "type": "object",
        "required": ["answer"],
        "properties": { "answer": { "type": "string" } }
    });
    assert!(validate_schema_text(schema.clone(), "no").is_err());
    assert!(validate_schema_text(schema, "{\"answer\":42}").is_err());
}

#[test]
fn f31a_bundled_assets_are_present() {
    let names = builtin_names();
    assert!(names.contains(&"hello-workflow"), "{names:?}");
    assert!(names.contains(&"deep-research"), "{names:?}");
}

#[test]
fn f31b_prompt_templates_are_present_and_unique() {
    let keys = bundled_template_keys();
    for expected in ["plan", "report", "research", "verify"] {
        assert!(keys.contains(&expected), "missing {expected}: {keys:?}");
    }
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), keys.len(), "duplicate template key: {keys:?}");
}

#[test]
fn rejects_oversized_inline_source_before_parsing() {
    let source = " ".repeat(super::testing::max_script_bytes() + 1);
    assert!(matches!(
        super::registry::resolve_inline(source),
        Err(super::registry::RegistryError::SourceTooLarge { .. })
    ));
}

#[tokio::test]
async fn failed_child_is_reported_to_the_script() {
    let source =
        script(r#"let answer = agent("example", #{label:"sample"}); complete(answer.success);"#);
    let report = run_script_with_mock_agents(
        &source,
        json!({}),
        vec![super::testing::MockAgentReply::failure()],
    )
    .await
    .expect("run");
    assert!(report.completed, "{:?}", report.error);
    assert_eq!(report.output, json!(false));
}
