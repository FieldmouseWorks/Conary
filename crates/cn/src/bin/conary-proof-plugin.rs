//! Thin binary entrypoint for the standalone shell-command `proof` / `prepare`
//! reference plugin (`docs/plugins.md#standalone-reference-plugins`).
fn main() -> std::process::ExitCode {
    conary_core::plugin::reference::proof::run_stdio()
}
