//! Validate the content already verified by apply_patch. Never reopen an edited
//! path on the host, since the patch may belong to a remote environment.
use codex_apply_patch::ApplyPatchAction;
use codex_apply_patch::ApplyPatchFileChange;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn project_script(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "rhai")
        && path
            .parent()
            .is_some_and(|dir| dir.ends_with(".codex/workflows"))
}

pub(crate) async fn check(action: &ApplyPatchAction, output: &mut String) {
    for (path, change) in action.changes() {
        let (target, source) = match change {
            ApplyPatchFileChange::Add { content } => (path, content),
            ApplyPatchFileChange::Update {
                move_path,
                new_content,
                ..
            } => (move_path.as_ref().unwrap_or(path), new_content),
            ApplyPatchFileChange::Delete { .. } => continue,
        };
        let path = target.to_path_buf();
        if !project_script(&path) {
            continue;
        }
        let warning = if source.len() > super::registry::MAX_WORKFLOW_SOURCE_BYTES {
            Some("workflow exceeds 1 MiB".to_owned())
        } else {
            let script = source.clone();
            let cancel = CancellationToken::new();
            let token = cancel.clone();
            let job = tokio::task::spawn_blocking(move || {
                codex_workflow::validate_script_with_cancel(&script, None, token)
            });
            match tokio::time::timeout(Duration::from_millis(100), job).await {
                Ok(Ok(Ok(report)))
                    if path.file_stem() != Some(std::ffi::OsStr::new(&report.name)) =>
                {
                    Some("file stem must match meta.name".into())
                }
                Ok(Ok(Err(error))) => Some(error.to_string()),
                Err(_) => {
                    cancel.cancel();
                    None
                }
                _ => None,
            }
        };
        if let Some(detail) = warning {
            output.push_str(&format!("\nWorkflow validation warning for {}: {detail}. Check with the workflow tool using validate_only: true.",path.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_project_scripts_are_checked() {
        assert!(project_script(Path::new(
            "/project/.codex/workflows/example.rhai"
        )));
        assert!(!project_script(Path::new("other/example.rhai")));
        assert!(!project_script(Path::new(".codex/workflows/example.md")));
    }
}
