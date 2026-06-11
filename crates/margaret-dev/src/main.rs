//! Dev launcher for `cargo run`.
//!
//! The TUI spawns `margaret-agent`, which spawns `margaret-llm` and the tool
//! servers — all resolved as **sibling binaries by path at runtime**, not as
//! compile-time dependencies. So a plain `cargo run` (which only builds the
//! default member) would launch the TUI against *stale* agent/llm/tool binaries,
//! silently running old code.
//!
//! This launcher is the workspace's `default-members`, so `cargo run` builds it,
//! then it rebuilds the **whole workspace** (fresh agent/llm/tools) and execs the
//! real `margaret` TUI. The nested `cargo build` is safe: the outer `cargo run`
//! has already finished building and released its locks before running us.

use std::process::{Command, exit};

fn main() {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());

    // Rebuild everything the TUI will spawn at runtime.
    eprintln!("margaret-dev: building workspace…");
    let built = Command::new(&cargo)
        .args(["build", "--workspace"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !built {
        eprintln!("margaret-dev: workspace build failed");
        exit(1);
    }

    // Launch the real TUI, a sibling of this binary, forwarding any extra args.
    let tui = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("margaret")))
        .unwrap_or_else(|| "margaret".into());

    let status = Command::new(&tui)
        .args(std::env::args_os().skip(1))
        .status();
    match status {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(err) => {
            eprintln!("margaret-dev: failed to launch {}: {err}", tui.display());
            exit(1);
        }
    }
}
