//! `margaret-tool-fs` — the filesystem tool server.
//!
//! Hosts the workspace file tools: `read_file`, `write_file`, `edit_file`, and
//! `list_dir`. Each tool is a small type implementing [`Tool`]; `main` hands
//! them to [`serve_tools`], which runs the synchronous JSON-RPC server.

use anyhow::{Context, bail};
use margaret_tool_core::{Risk, Tool, input_schema, serve_tools};
use schemars::JsonSchema;
use serde::Deserialize;

/// `read_file` — return a file's UTF-8 contents.
struct ReadFile;

#[derive(Deserialize, JsonSchema)]
struct ReadFileArgs {
    /// Path to the file to read.
    path: String,
}

impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read the UTF-8 contents of a file at the given path."
    }
    fn risk(&self) -> Risk {
        Risk::ReadOnly
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<ReadFileArgs>()
    }
    fn call(&self, arguments: serde_json::Value) -> anyhow::Result<String> {
        let args: ReadFileArgs = serde_json::from_value(arguments)?;
        std::fs::read_to_string(&args.path).with_context(|| format!("reading {}", args.path))
    }
}

/// `write_file` — create or overwrite a file with the given contents.
struct WriteFile;

#[derive(Deserialize, JsonSchema)]
struct WriteFileArgs {
    /// Path to the file to write (created if missing, overwritten if present).
    path: String,
    /// The full new contents of the file.
    contents: String,
}

impl Tool for WriteFile {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Create or overwrite a file with the given contents."
    }
    fn risk(&self) -> Risk {
        Risk::Mutating
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<WriteFileArgs>()
    }
    fn call(&self, arguments: serde_json::Value) -> anyhow::Result<String> {
        let args: WriteFileArgs = serde_json::from_value(arguments)?;
        let bytes = args.contents.len();
        std::fs::write(&args.path, args.contents)
            .with_context(|| format!("writing {}", args.path))?;
        Ok(format!("wrote {bytes} bytes to {}", args.path))
    }
}

/// `edit_file` — replace every occurrence of `find` with `replace` in a file.
struct EditFile;

#[derive(Deserialize, JsonSchema)]
struct EditFileArgs {
    /// Path to the file to edit.
    path: String,
    /// The exact substring to search for.
    find: String,
    /// The replacement substring.
    replace: String,
}

impl Tool for EditFile {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Replace every occurrence of `find` with `replace` in a file."
    }
    fn risk(&self) -> Risk {
        Risk::Mutating
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<EditFileArgs>()
    }
    fn call(&self, arguments: serde_json::Value) -> anyhow::Result<String> {
        let args: EditFileArgs = serde_json::from_value(arguments)?;
        let original = std::fs::read_to_string(&args.path)
            .with_context(|| format!("reading {}", args.path))?;
        let count = original.matches(&args.find).count();
        if count == 0 {
            bail!("no occurrences of {:?} in {}", args.find, args.path);
        }
        let updated = original.replace(&args.find, &args.replace);
        std::fs::write(&args.path, updated).with_context(|| format!("writing {}", args.path))?;
        Ok(format!("replaced {count} occurrence(s) in {}", args.path))
    }
}

/// `list_dir` — list the entries of a directory (directories marked with `/`).
struct ListDir;

#[derive(Deserialize, JsonSchema)]
struct ListDirArgs {
    /// Path to the directory to list.
    path: String,
}

impl Tool for ListDir {
    fn name(&self) -> &str {
        "list_dir"
    }
    fn description(&self) -> &str {
        "List the entries of a directory. Directories are suffixed with '/'."
    }
    fn risk(&self) -> Risk {
        Risk::ReadOnly
    }
    fn input_schema(&self) -> serde_json::Value {
        input_schema::<ListDirArgs>()
    }
    fn call(&self, arguments: serde_json::Value) -> anyhow::Result<String> {
        let args: ListDirArgs = serde_json::from_value(arguments)?;
        let entries =
            std::fs::read_dir(&args.path).with_context(|| format!("listing {}", args.path))?;

        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            names.push(if is_dir { format!("{name}/") } else { name });
        }
        names.sort();
        Ok(names.join("\n"))
    }
}

fn main() -> anyhow::Result<()> {
    serve_tools(
        "margaret-tool-fs",
        vec![
            Box::new(ReadFile),
            Box::new(WriteFile),
            Box::new(EditFile),
            Box::new(ListDir),
        ],
    )
}
