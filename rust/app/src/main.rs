//! Standalone pure-Rust `retrofetch` CLI & interactive TUI binary.

use std::process::ExitCode;

fn main() -> ExitCode {
    retrofetch_cli::run_cli(std::env::args_os())
}
