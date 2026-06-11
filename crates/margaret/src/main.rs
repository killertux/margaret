//! `margaret` — the terminal UI and user-facing entrypoint.
//!
//! It owns the real terminal, spawns [`margaret-agent`] as a child process, and
//! drives it over the child's stdin/stdout using the `session/*` protocol.
//!
//! The UI is structured as **Model–Update–View** (Elm/TEA) and runs **fully
//! synchronously** — no async runtime. It multiplexes its inputs (keyboard,
//! agent stdout/stderr) with std threads feeding one channel:
//! - [`model`] — all UI state, pure data, single-owner (no locks).
//! - [`message`] — every input is a `Msg`; effects are `Command`s.
//! - [`update`] — pure `(Model, Msg) -> Vec<Command>`; the only place state changes.
//! - [`view`] — pure render of `&Model`.
//! - [`runtime`] — the impure shell: reader threads turn IO into messages, the
//!   main thread runs the loop and writes command frames to the agent's stdin.

mod md;
mod message;
mod model;
mod runtime;
mod theme;
mod update;
mod view;

fn main() -> anyhow::Result<()> {
    runtime::run()
}
