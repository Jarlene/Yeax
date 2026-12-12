//! Shell-free file inspection for capability-limited workflow children.
use std::collections::BTreeMap;

use codex_exec_server::GetMetadataOptions;
use codex_exec_server::ReadFileOptions;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;

use crate::function_tool::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolEnvironments;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::ToolEnvironmentArgs;
use crate::tools::handlers::function_tool_environment;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::selected_executor;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) struct WorkflowReadHandler;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    contains: Option<String>,
    offset: Option<usize>,
}

impl ToolExecutor<ToolInvocation> for WorkflowReadHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("inspect_path")
    }

    fn spec(&self) -> ToolSpec {
        let properties = BTreeMap::from([
            (
                "path".to_string(),
                JsonSchema::string(Some("File or directory path.".into())),
            ),
            (
                "contains".to_string(),
                JsonSchema::string(Some(
                    "Only show lines or names containing this literal text.".into(),
                )),
            ),
            (
                "offset".to_string(),
                JsonSchema::integer(Some("Skip this many matching lines or entries.".into())),
            ),
            (
                "environment_id".to_string(),
                JsonSchema::string(Some("Optional executor environment id.".into())),
            ),
        ]);
        ToolSpec::Function(ResponsesApiTool {
            name: self.tool_name().to_string(),
            description: "List directory entries or read a UTF-8 file up to 4 MiB. Returns up to 200 matching lines per page.".into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(properties, Some(vec!["path".to_string()]), Some(false.into())),
            output_schema: None,
        })
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn handle<'a>(&'a self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'a>
    where
        ToolInvocation: 'a,
    {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "inspect_path expects function arguments".into(),
                ));
            };
            let args: ReadArgs = parse_arguments(arguments)?;
            let env = selected_executor(
                &invocation.environments,
                &invocation.step_context.environments,
            )?;
            let path = env
                .cwd()
                .join(&args.path)
                .map_err(|e| FunctionCallError::RespondToModel(e.to_string()))?;
            let sandbox = env.sandbox_context(None);
            let fs = env.environment().get_filesystem();
            let io = |error: std::io::Error| FunctionCallError::RespondToModel(error.to_string());
            let metadata = fs
                .get_metadata(&path, GetMetadataOptions::default(), Some(&sandbox))
                .await
                .map_err(io)?;
            let text = if metadata.is_directory {
                let mut entries = fs.read_directory(&path, Some(&sandbox)).await.map_err(io)?;
                entries.sort_by(|a, b| a.file_name.cmp(&b.file_name));
                entries
                    .into_iter()
                    .map(|entry| {
                        if entry.is_directory {
                            format!("{}/", entry.file_name)
                        } else {
                            entry.file_name
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else if metadata.is_file && metadata.size <= 4 * 1024 * 1024 {
                fs.read_file_text(&path, ReadFileOptions::default(), Some(&sandbox))
                    .await
                    .map_err(io)?
            } else {
                return Err(FunctionCallError::RespondToModel(
                    "Expected a directory or a regular file up to 4 MiB".into(),
                ));
            };
            let output = text
                .lines()
                .enumerate()
                .filter(|(_, line)| {
                    args.contains
                        .as_deref()
                        .is_none_or(|needle| line.contains(needle))
                })
                .skip(args.offset.unwrap_or_default())
                .take(200)
                .map(|(index, line)| {
                    format!(
                        "{}: {}",
                        index + 1,
                        line.chars().take(2000).collect::<String>()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            Ok(boxed_tool_output(FunctionToolOutput::from_text(
                output,
                Some(true),
            )))
        })
    }
}

impl CoreToolRuntime for WorkflowReadHandler {
    fn environments_for_input(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ToolEnvironments, FunctionCallError> {
        function_tool_environment(invocation, |args: ToolEnvironmentArgs| args.environment_id)
    }

    fn is_builtin_control_tool(&self) -> bool {
        true
    }
}
