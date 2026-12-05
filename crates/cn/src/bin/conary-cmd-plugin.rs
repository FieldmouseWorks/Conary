//! Thin binary entrypoint for the standalone generic CLI wrapper plugin for
//! `review`, `fix`, `judge`, and optionally `job`
//! (`docs/plugins.md#standalone-reference-plugins`).
fn main() -> std::process::ExitCode {
    conary_core::plugin::reference::cmd::run_stdio()
}
