//! Project a workflow child's current tool surface onto a request copy. An inherited
//! transcript can contain the parent's broader incremental declarations.
use crate::context::BaseInstructionsFragment;
use crate::context::ContextualUserFragment;
use crate::context::DeveloperInstructions;
use crate::context::MultiAgentRoleInstructions;
use crate::session::step_context::StepContext;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::BaseInstructionsProvenance;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_tools::ToolName;
use codex_tools::ToolSpec;

// Limit substitutions to the model's own instructions. Keep adjacent safety
// guidance, including restrictions on alternate ways to write files.
fn guidance(template: &str, patch: bool, shell: bool) -> String {
    let mut text = template.to_owned();
    if !patch {
        text = text
            .replace(
                "Use `apply_patch` for local file edits.",
                "Do not edit files.",
            )
            .replace(
                "Use `apply_patch` for manual code edits.",
                "Do not edit files.",
            )
            .replace(
                "Formatting commands and bulk mechanical rewrites do not need `apply_patch`.",
                "",
            )
            .replace("`apply_patch`", "a file editing tool");
    }
    if !shell {
        text = text
            .replace("exec_command", "unavailable shell tool")
            .replace("write_stdin", "unavailable session tool");
    }
    text
}

fn project(items: &mut Vec<ResponseItem>, model_owned: bool, patch: bool, shell: bool) {
    items.retain_mut(|item| {
        if matches!(item, ResponseItem::AdditionalTools { .. }) {
            return false;
        }
        let ResponseItem::Message {
            role,
            content,
            internal_chat_message_metadata_passthrough: Some(metadata),
            ..
        } = item
        else {
            return true;
        };
        let Some(kinds) = metadata.content_item_kinds.as_mut() else {
            return true;
        };
        if role != "developer" || kinds.len() != content.len() {
            return true;
        }
        // A single developer item may include both tool instructions and
        // unrelated policy. Keep kind and attribution indices aligned.
        for index in (0..kinds.len()).rev() {
            let kind = kinds[index].as_str();
            if matches!(
                kind,
                "tools.incremental_update"
                    | "tools.removed_definition"
                    | "tools.deferred_namespaces"
                    | MultiAgentRoleInstructions::KIND
                    | "multi_agent.mode_instructions"
                    | "multi_agent.usage_hint"
            ) {
                content.remove(index);
                kinds.remove(index);
                if let Some(attribution) = &mut metadata.content_item_metadata
                    && index < attribution.len()
                {
                    attribution.remove(index);
                }
            } else if model_owned
                && matches!(kind, BaseInstructionsFragment::KIND | "model.instructions")
                && let ContentItem::InputText { text } = &mut content[index]
            {
                *text = guidance(text, patch, shell);
            }
        }
        !content.is_empty()
    });
}

pub(super) fn restrict(
    items: &mut Vec<ResponseItem>,
    base: &mut BaseInstructions,
    step: &StepContext,
    incremental: bool,
) {
    let Some(mode) = step
        .turn
        .config
        .workflow_capability_mode
        .as_deref()
        .filter(|mode| *mode != "all")
    else {
        return;
    };
    let router = &step.tool_router;
    let patch = router.exposes_tool(&ToolName::plain("apply_patch"));
    let shell = router.exposes_tool(&ToolName::plain("exec_command"));
    let owned = matches!(
        base.provenance,
        Some(BaseInstructionsProvenance::Model { .. })
    );
    if owned {
        base.text = guidance(&base.text, patch, shell);
    }
    project(items, owned, patch, shell);
    let note = format!(
        "Workflow capability: {mode}. Use only currently declared tools. Ignore tool guidance from prior turns. Do not delegate. {} {}",
        if patch {
            "Use apply_patch for edits."
        } else {
            "Do not modify files."
        },
        if shell {
            "Shell commands must be read-only."
        } else {
            "Shell commands are unavailable."
        }
    );
    items.insert(
        0,
        ContextualUserFragment::into(DeveloperInstructions::new(note)),
    );
    if incremental {
        let specs = router
            .model_visible_specs()
            .iter()
            .filter(|s| !matches!(s, ToolSpec::WebSearch { .. }))
            .cloned()
            .collect::<Vec<_>>();
        match codex_tools::create_tools_json_for_responses_lite(&specs) {
            Ok(tools) => items.insert(
                0,
                ResponseItem::AdditionalTools {
                    id: None,
                    role: "developer".into(),
                    tools: tools.into(),
                },
            ),
            Err(error) => tracing::warn!(%error, "could not render workflow child tools"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_prompt_limits_guidance_without_losing_constraints() {
        let template = "Use `apply_patch` for local file edits. Do not edit with shell tricks.\nUse exec_command carefully. Preserve secrets.";
        let filtered = guidance(template, false, false);
        assert!(!filtered.contains("apply_patch"));
        assert!(!filtered.contains("exec_command"));
        assert!(filtered.contains("Do not edit with shell tricks."));
        assert!(filtered.contains("Preserve secrets."));
        assert!(guidance(template, true, false).contains("apply_patch"));
        assert!(guidance(template, false, true).contains("exec_command"));
    }

    #[test]
    fn workflow_prompt_replaces_inherited_catalog_and_preserves_custom_text() {
        let custom =
            ContextualUserFragment::into(DeveloperInstructions::new("Discuss exec_command"));
        let mut items = vec![
            ResponseItem::AdditionalTools {
                id: None,
                role: "developer".into(),
                tools: vec![serde_json::json!({"name":"exec_command"})].into(),
            },
            custom.clone(),
            ContextualUserFragment::into(BaseInstructionsFragment(
                "Use `apply_patch` for local file edits.".into(),
            )),
        ];
        let ResponseItem::Message {
            content,
            internal_chat_message_metadata_passthrough: Some(metadata),
            ..
        } = &mut items[1]
        else {
            panic!("expected developer fragment")
        };
        content.push(codex_protocol::models::input_text(
            "Use spawn_agent".to_string(),
        ));
        metadata.content_item_kinds.as_mut().unwrap().push(
            codex_protocol::models::ContentItemKind(MultiAgentRoleInstructions::KIND.into()),
        );
        project(&mut items, true, false, false);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], custom);
        assert!(
            !BaseInstructionsFragment::text_from_item(&items[1])
                .unwrap()
                .contains("apply_patch")
        );
    }
}
