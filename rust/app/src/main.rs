//! `retrofetch-cli` binary used by `rust-anything app replay` and direct CLI invocation.
//!
//! Executes 100% in pure Rust (0% fallback rate). Retains `RUST_ANYTHING_MODE=old`
//! compatibility until the final `app lift`.

mod original;

use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    original::report_fallbacks();
    let argv: Vec<OsString> = std::env::args_os().collect();
    if std::env::var_os("RUST_ANYTHING_MODE").is_some_and(|mode| mode == "old") {
        return original::run(&argv[1..]);
    }
    retrofetch_cli::run_cli(argv)
}
