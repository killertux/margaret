//! `margaret-tool-search` — the text-search tool server.
//!
//! Hosts a single `search` tool: a plain recursive substring search over the
//! workspace, returning `path:line: text` matches. Self-contained (no ripgrep
//! dependency); skips hidden entries, `target/`, and `.git/`.

use std::path::PathBuf;

use margaret_tool_core::{Risk, Tool, input_schema, serve_tools};
use schemars::JsonSchema;
use serde::Deserialize;

/// Cap on reported matches, so a broad query can't flood the model's context.
const MAX_MATCHES: usize = 200;

/// `search` — recursive case-sensitive substring search.
struct Search;

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    /// The substring to search for.
    query: String,
    /// Directory to search under (defaults to the current directory).
    #[serde(default)]
    path: Option<String>,
}

impl Tool for Search {
    fn name(&self) -> &str {
        "search"
    }
    fn description(&self) -> &str {
        "Recursively search files for a substring, returning `path:line: text` matches. \
         Skips hidden files, target/, and .git/."
    }
    fn risk(&self) -> Risk {
        Risk::ReadOnly
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<SearchArgs>()
    }
    fn call(&self, arguments: serde_json::Value) -> anyhow::Result<String> {
        let args: SearchArgs = serde_json::from_value(arguments)?;
        let root = PathBuf::from(args.path.unwrap_or_else(|| ".".to_string()));

        let mut matches = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(_) => continue, // unreadable dir — skip
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || name == "target" {
                    continue;
                }
                let path = entry.path();
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir {
                    stack.push(path);
                } else if let Ok(contents) = std::fs::read_to_string(&path) {
                    for (lineno, line) in contents.lines().enumerate() {
                        if line.contains(&args.query) {
                            matches.push(format!(
                                "{}:{}: {}",
                                path.display(),
                                lineno + 1,
                                line.trim()
                            ));
                            if matches.len() >= MAX_MATCHES {
                                matches.push(format!("[truncated at {MAX_MATCHES} matches]"));
                                return Ok(matches.join("\n"));
                            }
                        }
                    }
                }
            }
        }

        if matches.is_empty() {
            Ok(format!("no matches for {:?}", args.query))
        } else {
            Ok(matches.join("\n"))
        }
    }
}

fn main() -> anyhow::Result<()> {
    serve_tools("margaret-tool-search", vec![Box::new(Search)])
}
