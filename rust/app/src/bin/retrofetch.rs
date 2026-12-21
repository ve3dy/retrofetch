//! Standalone pure-Rust `retrofetch` binary (zero Python fallback).

use std::process::ExitCode;

fn main() -> ExitCode {
    retrofetch_cli::run_cli(std::env::args_os())
}
