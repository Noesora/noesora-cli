mod autosync;
mod cli;
mod cloud;
mod config;
mod doctor;
mod maintenance;
mod mcp;
mod memory_policy;
mod progress;
mod search_fallback;
mod setup;
mod sources;
mod tui;

fn main() -> std::process::ExitCode {
    cli::run()
}
