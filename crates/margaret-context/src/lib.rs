//! Workspace context discovery for Margaret.
//!
//! Two open conventions, discovered as the agent navigates the filesystem:
//!
//! - **AGENTS.md** ([agents.md](https://agents.md)) — plain-Markdown project
//!   instructions. The root file is loaded at session start; nested files are
//!   loaded along the path to whatever file the agent touches.
//! - **Agent Skills** ([agentskills.io](https://agentskills.io)) — a `SKILL.md`
//!   per skill directory under `.agents/skills/` (project) or
//!   `~/.margaret/skills/` (personal), with YAML frontmatter. Only name +
//!   description are advertised; the body is loaded on demand (see [`render`]).
//!
//! This crate is **synchronous and `tokio`-free**: it reads and parses files but
//! never runs shell commands. The dynamic `` !`cmd` `` injection in skill bodies
//! is split into [`shell_commands`] (pure scan) and [`render`] (pure splice), so
//! the caller runs the commands with whatever async runtime it likes and feeds
//! the outputs back in.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

/// Directory holding skills under a project/personal root: `<root>/.agents/skills`.
const PROJECT_SKILLS_SUBDIR: &str = ".agents/skills";
/// Directory holding personal skills under `$HOME`: `~/.margaret/skills`.
const PERSONAL_SKILLS_SUBDIR: &str = ".margaret/skills";

/// A discovered skill. Only [`name`](Skill::name)/[`description`](Skill::description)
/// are advertised to the model; [`path`](Skill::path) is read on invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Frontmatter `name`, else the skill directory's name.
    pub name: String,
    /// Frontmatter `description`, else the first paragraph of the body.
    pub description: String,
    /// The skill's directory (substituted for `${SKILL_DIR}`).
    pub dir: PathBuf,
    /// The `SKILL.md` file itself.
    pub path: PathBuf,
    /// False when frontmatter sets `disable-model-invocation: true`.
    pub model_invocable: bool,
}

/// YAML frontmatter fields we honour (all optional).
#[derive(Debug, Default, Deserialize)]
struct Frontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "disable-model-invocation")]
    disable_model_invocation: bool,
}

/// The directories from `workspace` down to the directory containing `accessed`,
/// inclusive, root-first. `accessed` is resolved relative to `workspace` when it
/// is relative. Returns empty if `accessed` escapes `workspace` (so discovery
/// never walks above the project root).
pub fn ancestor_dirs(workspace: &Path, accessed: &Path) -> Vec<PathBuf> {
    let workspace = normalize(workspace);
    let absolute = if accessed.is_absolute() {
        normalize(accessed)
    } else {
        normalize(&workspace.join(accessed))
    };

    // The directory the accessed path lives in (the path itself if it is a dir
    // is treated as a file — callers pass file paths; a trailing dir still works
    // because we only ever read AGENTS.md / .agents from each ancestor).
    let leaf = absolute.parent().unwrap_or(&absolute);
    let Ok(rel) = leaf.strip_prefix(&workspace) else {
        return Vec::new();
    };

    let mut dirs = vec![workspace.clone()];
    let mut current = workspace;
    for component in rel.components() {
        if let Component::Normal(part) = component {
            current = current.join(part);
            dirs.push(current.clone());
        }
    }
    dirs
}

/// Read `<dir>/AGENTS.md`. `None` if absent, unreadable, or empty.
pub fn load_agents_md(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("AGENTS.md")).ok()?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Skills under `<dir>/.agents/skills/<name>/SKILL.md`.
pub fn discover_project_skills(dir: &Path) -> Vec<Skill> {
    discover_in(&dir.join(PROJECT_SKILLS_SUBDIR))
}

/// Skills under `<home>/.margaret/skills/<name>/SKILL.md`.
pub fn discover_personal_skills(home: &Path) -> Vec<Skill> {
    discover_in(&home.join(PERSONAL_SKILLS_SUBDIR))
}

/// Parse every `<skills_root>/<name>/SKILL.md`, in stable (sorted) order.
fn discover_in(skills_root: &Path) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(skills_root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.iter().filter_map(|d| parse_skill(d)).collect()
}

/// Parse one skill directory into a [`Skill`], or `None` if it has no `SKILL.md`.
fn parse_skill(dir: &Path) -> Option<Skill> {
    let path = dir.join("SKILL.md");
    let text = std::fs::read_to_string(&path).ok()?;
    let (frontmatter, body) = split_frontmatter(&text);
    let fm: Frontmatter = frontmatter
        .and_then(|fm| serde_yml::from_str(fm).ok())
        .unwrap_or_default();

    let dir_name = dir.file_name()?.to_string_lossy().into_owned();
    let name = fm.name.unwrap_or(dir_name);
    let description = fm
        .description
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| first_paragraph(body));

    Some(Skill {
        name,
        description,
        dir: dir.to_path_buf(),
        path,
        model_invocable: !fm.disable_model_invocation,
    })
}

/// The body of a `SKILL.md` (or any file) with its leading `---` YAML
/// frontmatter block removed. Returns the whole text when there is no
/// frontmatter. Use this before [`render`] when re-reading a skill from disk.
pub fn strip_frontmatter(text: &str) -> &str {
    split_frontmatter(text).1
}

/// Split a `---`-delimited YAML frontmatter block off the front of `text`,
/// returning `(Some(frontmatter), body)` or `(None, whole_text)`.
fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let rest = match text.strip_prefix("---\n") {
        Some(rest) => rest,
        None => return (None, text),
    };
    // The closing fence is a line that is exactly `---`.
    match rest.split_once("\n---\n") {
        Some((fm, body)) => (Some(fm), body),
        // Tolerate a closing fence with no trailing newline (end of file).
        None => match rest
            .strip_suffix("\n---")
            .or_else(|| rest.strip_suffix("\n---\n"))
        {
            Some(fm) => (Some(fm), ""),
            None => (None, text),
        },
    }
}

/// The first non-empty paragraph of `body`, collapsed to a single line.
fn first_paragraph(body: &str) -> String {
    body.split("\n\n")
        .map(str::trim)
        .find(|p| !p.is_empty())
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The shell commands embedded in a skill body, in order. Recognises the inline
/// form `` !`cmd` `` only at the start of a line or immediately after
/// whitespace (so `` KEY=!`cmd` `` is left alone), and fenced ```` ```! ```` blocks.
/// Pair the result with [`render`], which splices outputs back in the same order.
pub fn shell_commands(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (cmd, _) in scan_injections(body) {
        out.push(cmd);
    }
    out
}

/// Render a skill body for the model: splice `outputs` into the `` !`cmd` ``
/// placeholders (aligned to [`shell_commands`] order), then substitute
/// `$ARGUMENTS`/`$N` and `${SKILL_DIR}`/`${CLAUDE_SKILL_DIR}`. Shell placeholders
/// are resolved against the *original* body first, so text injected via
/// `$ARGUMENTS` can never introduce a new command.
pub fn render(body: &str, args: &str, skill_dir: &Path, outputs: &[String]) -> String {
    // 1. Splice command outputs into the placeholders (right-to-left so earlier
    //    byte spans stay valid as we mutate).
    let mut spliced = body.to_string();
    let injections = scan_injections(body);
    for (i, (_, span)) in injections.iter().enumerate().rev() {
        let replacement = outputs.get(i).map(String::as_str).unwrap_or("");
        spliced.replace_range(span.clone(), replacement);
    }

    // 2. Substitute the skill directory.
    let dir = skill_dir.to_string_lossy();
    spliced = spliced
        .replace("${SKILL_DIR}", &dir)
        .replace("${CLAUDE_SKILL_DIR}", &dir);

    // 3. Substitute arguments: $ARGUMENTS (whole string) and $0/$1/… (positional,
    //    shell-style splitting). Done last so injected text is never re-scanned.
    substitute_arguments(&spliced, args)
}

/// A single `` !`cmd` `` or fenced ```` ```! ```` injection: its command text and
/// the byte span (in the original body) the rendered output replaces.
fn scan_injections(body: &str) -> Vec<(String, std::ops::Range<usize>)> {
    let bytes = body.as_bytes();
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // Fenced block: a line that is exactly ```! … closed by a ``` line.
        if at_line_start(body, i)
            && body[i..].starts_with("```!")
            && let Some(rel_end) = body[i..].find("\n```")
        {
            let open_line_end = body[i..]
                .find('\n')
                .map(|n| i + n + 1)
                .unwrap_or(body.len());
            let close_start = i + rel_end; // the '\n' before the closing fence
            let after_close = body[i + rel_end + 1..]
                .find('\n')
                .map(|n| i + rel_end + 1 + n + 1)
                .unwrap_or(body.len());
            let cmd = body[open_line_end..close_start].trim().to_string();
            found.push((cmd, i..after_close));
            i = after_close;
            continue;
        }
        // Inline form: ! at line start or after whitespace, then `…`.
        if bytes[i] == b'!'
            && (at_line_start(body, i) || prev_is_whitespace(body, i))
            && body[i + 1..].starts_with('`')
            && let Some(rel) = body[i + 2..].find('`')
        {
            let cmd_start = i + 2;
            let cmd_end = cmd_start + rel;
            let cmd = body[cmd_start..cmd_end].to_string();
            found.push((cmd, i..cmd_end + 1));
            i = cmd_end + 1;
            continue;
        }
        i += 1;
    }
    found
}

fn at_line_start(body: &str, i: usize) -> bool {
    i == 0 || body.as_bytes()[i - 1] == b'\n'
}

fn prev_is_whitespace(body: &str, i: usize) -> bool {
    body[..i]
        .chars()
        .next_back()
        .is_some_and(char::is_whitespace)
}

/// Substitute `$ARGUMENTS` (full string) and `$0`/`$1`/… (positional, shell-style
/// quoted) into `text`. If `$ARGUMENTS` is absent but `args` is non-empty, append
/// `ARGUMENTS: <args>` so the model still sees what was passed (per the spec).
fn substitute_arguments(text: &str, args: &str) -> String {
    let positional = split_args(args);
    let mut out = text.to_string();
    for (i, value) in positional.iter().enumerate() {
        out = out.replace(&format!("${i}"), value);
    }
    if out.contains("$ARGUMENTS") {
        out = out.replace("$ARGUMENTS", args);
    } else if !args.trim().is_empty() {
        out = format!("{}\n\nARGUMENTS: {args}", out.trim_end());
    }
    out
}

/// Split an argument string shell-style: whitespace-separated, with `"…"`/`'…'`
/// grouping multi-word values.
fn split_args(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;
    for ch in args.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if in_token {
        out.push(current);
    }
    out
}

/// Lexically normalize a path (resolve `.`/`..` without touching the filesystem),
/// so prefix checks and ancestor walks are stable for relative inputs.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ancestor_dirs_walks_root_to_leaf() {
        let ws = Path::new("/repo");
        let dirs = ancestor_dirs(ws, Path::new("/repo/a/b/file.rs"));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/repo"),
                PathBuf::from("/repo/a"),
                PathBuf::from("/repo/a/b"),
            ]
        );
    }

    #[test]
    fn ancestor_dirs_resolves_relative_against_workspace() {
        let dirs = ancestor_dirs(Path::new("/repo"), Path::new("a/file.rs"));
        assert_eq!(dirs, vec![PathBuf::from("/repo"), PathBuf::from("/repo/a")]);
    }

    #[test]
    fn ancestor_dirs_refuses_to_escape_workspace() {
        assert!(ancestor_dirs(Path::new("/repo"), Path::new("/etc/passwd")).is_empty());
        assert!(ancestor_dirs(Path::new("/repo"), Path::new("../secret")).is_empty());
    }

    #[test]
    fn split_frontmatter_separates_yaml_from_body() {
        let (fm, body) = split_frontmatter("---\nname: x\n---\nhello\n");
        assert_eq!(fm, Some("name: x"));
        assert_eq!(body, "hello\n");

        let (fm, body) = split_frontmatter("no frontmatter here");
        assert_eq!(fm, None);
        assert_eq!(body, "no frontmatter here");
    }

    #[test]
    fn first_paragraph_collapses_whitespace() {
        assert_eq!(
            first_paragraph("\n  first  line\nstill\n\nsecond"),
            "first line still"
        );
    }

    #[test]
    fn shell_commands_obeys_the_recognition_rule() {
        let body = "start !`echo a` mid\nKEY=!`echo skip`\n```!\necho b\n```\n";
        // Inline after whitespace + the fenced block; the `KEY=!` form is ignored.
        assert_eq!(
            shell_commands(body),
            vec!["echo a".to_string(), "echo b".to_string()]
        );
    }

    #[test]
    fn render_splices_outputs_then_arguments_and_dir() {
        // `!` after whitespace is recognised; ${SKILL_DIR} and $ARGUMENTS substitute.
        let body = "out= !`echo hi` dir=${SKILL_DIR} arg=$ARGUMENTS";
        let rendered = render(body, "world", Path::new("/s/greet"), &["HELLO".to_string()]);
        assert_eq!(rendered, "out= HELLO dir=/s/greet arg=world");
    }

    #[test]
    fn render_appends_arguments_when_no_placeholder() {
        let rendered = render("do the thing", "x y", Path::new("/s"), &[]);
        assert_eq!(rendered, "do the thing\n\nARGUMENTS: x y");
    }

    #[test]
    fn split_args_groups_quoted_values() {
        assert_eq!(
            split_args(r#"hello "two words" 'three more words'"#),
            vec!["hello", "two words", "three more words"]
        );
    }
}
