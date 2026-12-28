use crate::tool::{Tool, ToolContext, ToolDescriptor, ToolError};
use crate::tool_host::{Capability, CapabilityResult, FileSearch, GrepQuery};
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;

pub struct Glob;
pub struct Grep;

#[derive(Deserialize)]
struct SearchArgs {
    path: Option<String>,
    offset: Option<usize>,
    pattern: String,
    glob: Option<String>,
    max_results: Option<usize>,
    max_matches: Option<usize>,
    literal: Option<bool>,
    ignore_case: Option<bool>,
    context: Option<usize>,
}

fn descriptor(grep: bool) -> ToolDescriptor {
    let mut properties = json!({
        "path": {"type": ["string", "null"], "description": "Search base (default: process working directory)."},
        "pattern": {"type": "string", "description": if grep {
            "Line regex, or literal text with literal=true."
        } else {
            "Base-relative file glob; use ** for recursive matching."
        }},
        "offset": {"type": ["integer", "null"], "minimum": 1, "description": "1-based path or match offset (default: 1)."},
    });
    let limit = if grep { "max_matches" } else { "max_results" };
    properties[limit] = json!({"type": ["integer", "null"], "minimum": 1, "maximum": 1000, "description": "Maximum paths or matching lines in this page (default: 100)."});
    if grep {
        properties["glob"] = json!({"type": ["string", "null"], "description": "Optional base-relative filename glob, e.g. **/*.rs."});
        properties["literal"] = json!({"type": ["boolean", "null"], "description": "Search for literal text (default: false)."});
        properties["ignore_case"] = json!({"type": ["boolean", "null"], "description": "Ignore letter case (default: false)."});
        properties["context"] = json!({"type": ["integer", "null"], "minimum": 0, "maximum": 5, "description": "Lines before and after each match (default: 0)."});
    }
    let required: Vec<_> = properties
        .as_object()
        .expect("object schema")
        .keys()
        .cloned()
        .collect();
    ToolDescriptor {
        name: if grep { "grep" } else { "glob" }.into(),
        description: if grep {
            "Search granted text files for matching lines without shell. Skips ignored paths, binary files and symlinks. Reuse the reported offset to continue."
        } else {
            "List sorted granted files matching a glob without shell. Skips ignored paths and symlinks. Reuse the reported offset to continue."
        }.into(),
        parameters: json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false}),
    }
}

async fn execute(grep: bool, arguments: Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let args: SearchArgs = serde_json::from_value(arguments)
        .map_err(|e| ToolError::InvalidArgument(format!("Invalid file search arguments: {e}")))?;
    let (glob, query, limit) = if grep {
        (
            args.glob,
            Some(GrepQuery {
                pattern: args.pattern,
                literal: args.literal.unwrap_or(false),
                ignore_case: args.ignore_case.unwrap_or(false),
                context: args.context.unwrap_or(0),
            }),
            args.max_matches,
        )
    } else {
        (Some(args.pattern), None, args.max_results)
    };
    let capability = Capability::FileSearch(FileSearch {
        path: args.path.unwrap_or_else(|| ".".into()),
        glob,
        grep: query,
        offset: args.offset.unwrap_or(1),
        limit: limit.unwrap_or(100),
        deadline: ctx.call_deadline,
        cancel: ctx.call_cancel.clone(),
    });
    match ctx.host().request(&capability, ctx.grants()).await? {
        CapabilityResult::FileSearch(page) => Ok(page),
        _ => Err(ToolError::Execution(
            "Unexpected host result for file search capability".into(),
        )),
    }
}

impl Tool for Glob {
    fn descriptor(&self) -> ToolDescriptor {
        descriptor(false)
    }

    fn strict_schema(&self) -> bool {
        true
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        Box::pin(execute(false, arguments, ctx))
    }
}

impl Tool for Grep {
    fn descriptor(&self) -> ToolDescriptor {
        descriptor(true)
    }

    fn strict_schema(&self) -> bool {
        true
    }

    fn execute<'a>(
        &'a self,
        arguments: Value,
        ctx: &'a ToolContext,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'a>> {
        Box::pin(execute(true, arguments, ctx))
    }
}
