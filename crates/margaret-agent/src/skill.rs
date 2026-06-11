//! The built-in `skill` tool.
//!
//! Like [`ask`](crate::ask), `skill` is handled by the agent rather than routed
//! to a tool server. It implements the model-invoked half of the Agent Skills
//! spec: the tool's *description* advertises every discovered skill (name +
//! one-line description — progressive disclosure), and invoking it loads the
//! chosen `SKILL.md` body into context as the tool result.
//!
//! Discovery itself lives in [`margaret_context`]; this module owns the manifest
//! the model sees and the async render (running the body's `` !`cmd` ``
//! injections via [`tokio::process`] before substituting `$ARGUMENTS`).

use std::path::Path;

use margaret_context::Skill;
use margaret_protocol::llm::ToolDef;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

/// The model-facing name of the built-in tool.
pub const SKILL_TOOL: &str = "skill";

/// Per-skill cap on the description text in the manifest, to bound tokens.
const MAX_DESCRIPTION: usize = 1024;

/// The model's arguments to `skill`.
#[derive(Debug, Deserialize)]
struct SkillArgs {
    /// Which skill to load (its `name`).
    name: String,
    /// Optional arguments passed to the skill (`$ARGUMENTS`/`$N`).
    #[serde(default)]
    arguments: String,
}

/// The manifest entry advertised to the model, listing the loadable skills.
/// Callers should only add this when at least one model-invocable skill exists.
pub fn tool_def(skills: &[Skill]) -> ToolDef {
    let mut listing = String::new();
    let mut names: Vec<&str> = Vec::new();
    for skill in skills.iter().filter(|s| s.model_invocable) {
        names.push(&skill.name);
        let mut desc = skill.description.replace('\n', " ");
        if desc.chars().count() > MAX_DESCRIPTION {
            desc = desc.chars().take(MAX_DESCRIPTION).collect();
        }
        listing.push_str(&format!("\n- {}: {}", skill.name, desc));
    }

    ToolDef {
        name: SKILL_TOOL.to_string(),
        description: format!(
            "Load a skill — a reusable, project- or user-defined instruction set — when its \
             description matches the task. Its content is loaded into context for you to follow. \
             Pass `arguments` if the skill expects input. Available skills:{listing}"
        ),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "enum": names,
                    "description": "Which skill to load."
                },
                "arguments": {
                    "type": "string",
                    "description": "Optional arguments for the skill."
                }
            },
            "required": ["name"]
        }),
    }
}

/// Load and render the named skill, returning `(content, is_error)`. Runs the
/// body's `` !`cmd` `` injections (cwd = `workspace`) unless `shell_enabled` is
/// false, then substitutes arguments. Races against `token` like
/// [`ask::ask_user`](crate::ask::ask_user).
pub async fn invoke(
    skills: &[Skill],
    workspace: &Path,
    arguments: &str,
    token: &CancellationToken,
    shell_enabled: bool,
) -> (String, bool) {
    tokio::select! {
        biased;
        _ = token.cancelled() => ("[cancelled]".to_string(), true),
        result = render(skills, workspace, arguments, shell_enabled) => result,
    }
}

async fn render(
    skills: &[Skill],
    workspace: &Path,
    arguments: &str,
    shell_enabled: bool,
) -> (String, bool) {
    let args: SkillArgs = match serde_json::from_str(arguments) {
        Ok(args) => args,
        Err(err) => return (format!("invalid skill arguments: {err}"), true),
    };
    let Some(skill) = skills
        .iter()
        .find(|s| s.name == args.name && s.model_invocable)
    else {
        return (format!("unknown skill: {}", args.name), true);
    };

    let raw = match tokio::fs::read_to_string(&skill.path).await {
        Ok(raw) => raw,
        Err(err) => return (format!("could not read skill {}: {err}", skill.name), true),
    };
    let body = margaret_context::strip_frontmatter(&raw);

    // Resolve the body's `!`cmd`` injections to their stdout (or leave them
    // literal when shell execution is disabled by policy).
    let commands = margaret_context::shell_commands(body);
    let outputs = if shell_enabled {
        run_commands(&commands, workspace).await
    } else {
        Vec::new()
    };

    (
        margaret_context::render(body, &args.arguments, &skill.dir, &outputs),
        false,
    )
}

/// Run each command with `sh -c` in `workspace`, returning trimmed stdout (or a
/// short error marker) per command, aligned to the input order.
async fn run_commands(commands: &[String], workspace: &Path) -> Vec<String> {
    let mut outputs = Vec::with_capacity(commands.len());
    for command in commands {
        let result = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(workspace)
            .output()
            .await;
        let text = match result {
            Ok(out) => String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
            Err(err) => format!("[command failed: {err}]"),
        };
        outputs.push(text);
    }
    outputs
}
