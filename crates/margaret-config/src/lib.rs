//! `margaret-config` — layered configuration loading.
//!
//! Resolves settings from, in increasing precedence:
//! 1. the **home config** — see [`home_config_candidates`]. Best place for the
//!    secret API key. We honour `~/.config/margaret/config.toml` on every
//!    platform (the common convention) *and* the OS-native config dir (on
//!    macOS, `~/Library/Application Support/margaret/config.toml`).
//! 2. the **project file** — `./margaret.toml` in the working directory.
//!    Good for non-secret overrides like the model.
//! 3. **environment variables** — `OPENROUTER_API_KEY`, `MARGARET_MODEL`.
//!
//! See `ARCHITECTURE.md` §11.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// Environment variable holding the OpenRouter API key.
pub const API_KEY_ENV: &str = "OPENROUTER_API_KEY";
/// Environment variable selecting the model slug.
pub const MODEL_ENV: &str = "MARGARET_MODEL";
/// Environment variable selecting the UI theme.
pub const THEME_ENV: &str = "MARGARET_THEME";
/// Environment variable selecting the LLM provider backend.
pub const PROVIDER_ENV: &str = "MARGARET_LLM_PROVIDER";
/// Environment variable toggling skill `` !`cmd` `` shell-injection (off by default).
pub const SKILL_SHELL_ENV: &str = "MARGARET_SKILL_SHELL";
/// Model used when nothing else specifies one.
pub const DEFAULT_MODEL: &str = "openai/gpt-4o-mini";
/// Project-local config file name.
pub const PROJECT_FILE: &str = "margaret.toml";

/// What to do before running a tool of a given risk class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Run without asking.
    Auto,
    /// Ask the human first.
    Prompt,
    /// Never run; report a policy denial to the model.
    Deny,
}

/// Which UI theme the TUI renders with. `Light` is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeKind {
    /// Light palette (Catppuccin Latte).
    #[default]
    Light,
    /// Dark palette (Catppuccin Mocha).
    Dark,
}

impl ThemeKind {
    /// Parse a theme name (case-insensitive), e.g. from a `/theme` command.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    /// The canonical lowercase name (matches the TOML representation).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// Which LLM provider backend `margaret-llm` uses.
///
/// `OpenRouter` (default) uses the `openrouter-rs` SDK, which streams reasoning
/// tokens. `Llm` uses the generic `llm` crate (OpenRouter backend) — no
/// streamed reasoning, kept as an alternative.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    /// `openrouter-rs` SDK (reasoning-capable).
    #[default]
    OpenRouter,
    /// The generic `llm` crate.
    Llm,
}

impl Provider {
    /// Parse a provider name (case-insensitive).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "openrouter" => Some(Self::OpenRouter),
            "llm" => Some(Self::Llm),
            _ => None,
        }
    }

    /// The canonical lowercase name (matches the TOML/env representation).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenRouter => "openrouter",
            Self::Llm => "llm",
        }
    }
}

/// Per-risk approval policy. Defaults: read-only auto, the rest prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalPolicy {
    /// Action for read-only tools.
    pub read_only: Action,
    /// Action for state-mutating tools.
    pub mutating: Action,
    /// Action for dangerous tools (e.g. arbitrary shell).
    pub dangerous: Action,
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        Self {
            read_only: Action::Auto,
            mutating: Action::Prompt,
            dangerous: Action::Prompt,
        }
    }
}

/// Fully resolved configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// OpenRouter API key, if configured anywhere.
    pub api_key: Option<String>,
    /// Model slug (always populated, falling back to [`DEFAULT_MODEL`]).
    pub model: String,
    /// Tool approval policy.
    pub approval: ApprovalPolicy,
    /// UI theme for the TUI.
    pub theme: ThemeKind,
    /// LLM provider backend for `margaret-llm`.
    pub provider: Provider,
    /// Whether skill bodies may run `` !`cmd` `` shell-injection. **Off by
    /// default** — a skill can run arbitrary shell ungated by the approval
    /// policy, so it must be opted into.
    pub skill_shell: bool,
}

/// One config layer as parsed from a TOML file. Fields are optional so layers
/// overlay cleanly — a missing field leaves the lower layer's value intact.
#[derive(Debug, Default, Clone, Deserialize)]
struct Layer {
    api_key: Option<String>,
    model: Option<String>,
    theme: Option<ThemeKind>,
    provider: Option<Provider>,
    /// `[approval]` sub-table. A later layer's table replaces the lower one
    /// wholesale (approval is rarely split across files); within a single table,
    /// unset fields fall back to defaults in [`resolve`].
    approval: Option<ApprovalLayer>,
    /// `[skills]` sub-table (skill execution policy).
    skills: Option<SkillsLayer>,
}

/// The `[approval]` table as parsed from a file (all fields optional).
#[derive(Debug, Default, Clone, Deserialize)]
struct ApprovalLayer {
    read_only: Option<Action>,
    mutating: Option<Action>,
    dangerous: Option<Action>,
}

/// The `[skills]` table as parsed from a file (all fields optional).
#[derive(Debug, Default, Clone, Deserialize)]
struct SkillsLayer {
    /// Allow skill bodies to run `` !`cmd` `` shell-injection.
    shell: Option<bool>,
}

impl Layer {
    /// Overlay `other` on top of `self`: `other`'s set fields win.
    fn merge(self, other: Layer) -> Layer {
        Layer {
            api_key: other.api_key.or(self.api_key),
            model: other.model.or(self.model),
            theme: other.theme.or(self.theme),
            provider: other.provider.or(self.provider),
            approval: other.approval.or(self.approval),
            skills: other.skills.or(self.skills),
        }
    }

    /// Parse a TOML file, returning an empty layer if it is absent or unreadable.
    fn from_file(path: &Path) -> Layer {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(_) => Layer::default(),
        }
    }
}

/// Candidate home config files, lowest → highest precedence.
///
/// `dirs::config_dir()` is OS-native (macOS: `~/Library/Application Support`),
/// but users overwhelmingly expect `~/.config/...`, so we check both — plus an
/// explicit `XDG_CONFIG_HOME` override. Duplicates (the Linux case, where all
/// three coincide) are removed while preserving order.
pub fn home_config_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = dirs::config_dir() {
        paths.push(dir.join("margaret").join("config.toml"));
    }
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".config").join("margaret").join("config.toml"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        paths.push(PathBuf::from(xdg).join("margaret").join("config.toml"));
    }

    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| seen.insert(path.clone()));
    paths
}

/// Load configuration from all layers using the real environment and filesystem.
pub fn load() -> Config {
    let homes = home_config_candidates();
    let home_refs: Vec<&Path> = homes.iter().map(PathBuf::as_path).collect();
    let env = Layer {
        api_key: std::env::var(API_KEY_ENV).ok(),
        model: std::env::var(MODEL_ENV).ok(),
        theme: std::env::var(THEME_ENV)
            .ok()
            .and_then(|t| ThemeKind::parse(&t)),
        provider: std::env::var(PROVIDER_ENV)
            .ok()
            .and_then(|p| Provider::parse(&p)),
        approval: None,
        skills: std::env::var(SKILL_SHELL_ENV)
            .ok()
            .and_then(|v| parse_bool(&v))
            .map(|shell| SkillsLayer { shell: Some(shell) }),
    };
    resolve(&home_refs, Path::new(PROJECT_FILE), env)
}

/// Parse a boolean flag from an env value (case-insensitive). `None` for values
/// that aren't clearly truthy/falsy, so a typo doesn't silently flip a default.
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Pure layering, separated for testability: home files → project file → env.
fn resolve(homes: &[&Path], project: &Path, env: Layer) -> Config {
    let mut layer = Layer::default();
    for home in homes {
        layer = layer.merge(Layer::from_file(home));
    }
    layer = layer.merge(Layer::from_file(project));
    layer = layer.merge(env);

    let defaults = ApprovalPolicy::default();
    let approval = layer.approval.unwrap_or_default();

    Config {
        api_key: layer.api_key.filter(|k| !k.is_empty()),
        model: layer
            .model
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
        approval: ApprovalPolicy {
            read_only: approval.read_only.unwrap_or(defaults.read_only),
            mutating: approval.mutating.unwrap_or(defaults.mutating),
            dangerous: approval.dangerous.unwrap_or(defaults.dangerous),
        },
        theme: layer.theme.unwrap_or_default(),
        provider: layer.provider.unwrap_or_default(),
        skill_shell: layer.skills.and_then(|s| s.shell).unwrap_or(false),
    }
}

/// Persist the chosen `theme` to the user's config file, preserving every other
/// key. Writes to the highest-precedence existing home config file, or creates
/// the conventional `~/.config/margaret/config.toml` if none exist yet. Returns
/// the path written.
pub fn save_theme(theme: ThemeKind) -> anyhow::Result<PathBuf> {
    let path = config_write_path().context("no writable config location found")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }

    // Merge into the existing document so api_key/model/[approval] survive.
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let serialized = set_theme_in_toml(&existing, theme)?;
    std::fs::write(&path, serialized).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Set `theme` in a TOML document, preserving every other key. Pure, so the
/// key-preserving merge can be tested without touching the real config file.
fn set_theme_in_toml(existing: &str, theme: ThemeKind) -> anyhow::Result<String> {
    let mut doc: toml::Table = toml::from_str(existing).unwrap_or_default();
    doc.insert(
        "theme".to_string(),
        toml::Value::String(theme.as_str().to_string()),
    );
    toml::to_string_pretty(&doc).context("serializing config")
}

/// Where `save_theme` writes: the highest-precedence home config that already
/// exists, else the conventional `~/.config/margaret/config.toml`.
fn config_write_path() -> Option<PathBuf> {
    let candidates = home_config_candidates();
    if let Some(existing) = candidates.iter().rev().find(|p| p.exists()) {
        return Some(existing.clone());
    }
    dirs::home_dir()
        .map(|home| home.join(".config").join("margaret").join("config.toml"))
        .or_else(|| candidates.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write(path: &Path, contents: &str) {
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
    }

    fn tmp(name: &str) -> PathBuf {
        // Unique-enough per test name; no randomness needed.
        std::env::temp_dir().join(format!("margaret-config-test-{name}.toml"))
    }

    #[test]
    fn default_model_when_nothing_set() {
        let missing = tmp("none-a");
        let config = resolve(&[], &missing, Layer::default());
        assert_eq!(config.model, DEFAULT_MODEL);
        assert_eq!(config.api_key, None);
        assert_eq!(config.approval, ApprovalPolicy::default());
        assert_eq!(config.theme, ThemeKind::Light); // light is the default
        assert_eq!(config.provider, Provider::OpenRouter); // SDK by default
        assert!(
            !config.skill_shell,
            "skill shell-injection is off by default"
        );
    }

    #[test]
    fn skill_shell_off_by_default_and_opt_in_via_table() {
        assert_eq!(parse_bool("TRUE"), Some(true));
        assert_eq!(parse_bool("off"), Some(false));
        assert_eq!(parse_bool("maybe"), None);

        let home = tmp("skills");
        write(&home, "[skills]\nshell = true\n");
        let config = resolve(&[&home], &tmp("none-skills"), Layer::default());
        assert!(config.skill_shell, "[skills] shell = true should enable it");
        let _ = std::fs::remove_file(&home);
    }

    #[test]
    fn provider_parses_and_loads_from_file() {
        assert_eq!(Provider::parse("OpenRouter"), Some(Provider::OpenRouter));
        assert_eq!(Provider::parse("llm"), Some(Provider::Llm));
        assert_eq!(Provider::parse("nope"), None);

        let home = tmp("provider");
        write(&home, "provider = \"llm\"\n");
        let config = resolve(&[&home], &tmp("none-prov"), Layer::default());
        assert_eq!(config.provider, Provider::Llm);
        let _ = std::fs::remove_file(&home);
    }

    #[test]
    fn theme_parses_and_loads_from_file() {
        assert_eq!(ThemeKind::parse("Dark"), Some(ThemeKind::Dark));
        assert_eq!(ThemeKind::parse("  light "), Some(ThemeKind::Light));
        assert_eq!(ThemeKind::parse("solarized"), None);

        let home = tmp("theme");
        write(&home, "theme = \"dark\"\n");
        let missing = tmp("none-theme");
        let config = resolve(&[&home], &missing, Layer::default());
        assert_eq!(config.theme, ThemeKind::Dark);
        let _ = std::fs::remove_file(&home);
    }

    #[test]
    fn set_theme_in_toml_preserves_other_keys() {
        let existing =
            "api_key = \"secret\"\nmodel = \"x/y\"\n\n[approval]\ndangerous = \"deny\"\n";
        let out = set_theme_in_toml(existing, ThemeKind::Dark).unwrap();
        // Re-parse to verify nothing was lost and the theme was set.
        let back = resolve_str(&out);
        assert_eq!(back.api_key.as_deref(), Some("secret"));
        assert_eq!(back.model, "x/y");
        assert_eq!(back.approval.dangerous, Action::Deny);
        assert_eq!(back.theme, ThemeKind::Dark);

        // Setting again replaces, doesn't duplicate.
        let out2 = set_theme_in_toml(&out, ThemeKind::Light).unwrap();
        assert_eq!(out2.matches("theme").count(), 1);
        assert_eq!(resolve_str(&out2).theme, ThemeKind::Light);
    }

    /// Resolve a single in-memory TOML layer (no files, no env).
    fn resolve_str(toml_text: &str) -> Config {
        let path = tmp("resolve-str");
        write(&path, toml_text);
        let config = resolve(&[&path], &tmp("missing-rs"), Layer::default());
        let _ = std::fs::remove_file(&path);
        config
    }

    #[test]
    fn approval_table_partially_overrides_defaults() {
        let home = tmp("approval");
        // Only `dangerous` is set; the others keep their defaults.
        write(&home, "[approval]\ndangerous = \"deny\"\n");
        let missing = tmp("none-e");
        let config = resolve(&[&home], &missing, Layer::default());
        assert_eq!(config.approval.read_only, Action::Auto);
        assert_eq!(config.approval.mutating, Action::Prompt);
        assert_eq!(config.approval.dangerous, Action::Deny);
        let _ = std::fs::remove_file(&home);
    }

    #[test]
    fn home_file_supplies_key_and_model() {
        let home = tmp("home");
        write(&home, "api_key = \"home-key\"\nmodel = \"home/model\"\n");
        let missing = tmp("none-b");
        let config = resolve(&[&home], &missing, Layer::default());
        assert_eq!(config.api_key.as_deref(), Some("home-key"));
        assert_eq!(config.model, "home/model");
        let _ = std::fs::remove_file(&home);
    }

    #[test]
    fn later_home_candidate_overrides_earlier() {
        // Mirrors macOS: a key in the second candidate (~/.config) is found even
        // when the first candidate (Library) is absent — and wins if both exist.
        let native = tmp("native");
        write(&native, "model = \"native/model\"\n");
        let dotconfig = tmp("dotconfig");
        write(&dotconfig, "api_key = \"dotconfig-key\"\n");
        let missing = tmp("none-d");
        let config = resolve(&[&native, &dotconfig], &missing, Layer::default());
        assert_eq!(config.api_key.as_deref(), Some("dotconfig-key"));
        assert_eq!(config.model, "native/model");
        let _ = std::fs::remove_file(&native);
        let _ = std::fs::remove_file(&dotconfig);
    }

    #[test]
    fn project_file_overrides_home_model_but_keeps_key() {
        let home = tmp("home2");
        write(&home, "api_key = \"home-key\"\nmodel = \"home/model\"\n");
        let project = tmp("project");
        write(&project, "model = \"project/model\"\n");
        let config = resolve(&[&home], &project, Layer::default());
        assert_eq!(config.api_key.as_deref(), Some("home-key"));
        assert_eq!(config.model, "project/model");
        let _ = std::fs::remove_file(&home);
        let _ = std::fs::remove_file(&project);
    }

    #[test]
    fn env_wins_over_files() {
        let home = tmp("home3");
        write(&home, "api_key = \"home-key\"\nmodel = \"home/model\"\n");
        let missing = tmp("none-c");
        let env = Layer {
            api_key: Some("env-key".to_string()),
            model: Some("env/model".to_string()),
            theme: None,
            provider: None,
            approval: None,
            skills: None,
        };
        let config = resolve(&[&home], &missing, env);
        assert_eq!(config.api_key.as_deref(), Some("env-key"));
        assert_eq!(config.model, "env/model");
        let _ = std::fs::remove_file(&home);
    }
}
