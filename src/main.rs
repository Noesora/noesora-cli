mod autosync;
mod cli;
mod cloud;
mod config;
mod mcp;
mod memory_policy;
mod sources;
mod tui;

fn main() -> std::process::ExitCode {
    cli::run()
}
