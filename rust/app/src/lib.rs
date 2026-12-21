//! Pure Rust Retrofetch CLI & interactive TUI entrypoint library.

pub mod cli;
pub mod commands;
pub mod display;
pub mod table;
pub mod tui_backend;

use std::ffi::OsString;
use std::io::IsTerminal;
use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use crate::cli::{Cli, Command, TuiArgs};

/// Install the default `rustls` ring crypto provider once per process.
pub fn ensure_crypto_provider() {
    retrofetch_sources::http::ensure_crypto_provider();
}

/// Parse arguments and execute the requested Retrofetch CLI command or TUI.
pub fn run_cli<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    ensure_crypto_provider();

    let parsed = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            let code = err.exit_code() as u8;
            let _ = err.print();
            return ExitCode::from(code);
        }
    };

    if parsed.version {
        println!("retrofetch {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let Some(cmd) = parsed.command else {
        if std::io::stdout().is_terminal() {
            return run_async(commands::run_tui_cmd(TuiArgs::default()));
        }
        let mut cmd = Cli::command();
        let _ = cmd.print_help();
        println!();
        return ExitCode::SUCCESS;
    };

    match cmd {
        Command::Init(a) => commands::run_init(a),
        Command::Consoles(a) => commands::run_consoles(a),
        Command::Verify(a) => commands::run_verify(a),
        Command::Report(a) => commands::run_report(a),
        Command::Handheld(a) => commands::run_handheld(a),
        Command::Download(a) => run_async(commands::run_download(a)),
        Command::Bios(a) => run_async(commands::run_bios(a)),
        Command::Tui(a) => run_async(commands::run_tui_cmd(a)),
        Command::Setup(a) => run_async(commands::run_setup(a)),
    }
}

fn run_async<F>(fut: F) -> ExitCode
where
    F: Future<Output = ExitCode>,
{
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(fut),
        Err(err) => {
            eprintln!("Failed to initialize async runtime: {err}");
            ExitCode::from(1)
        }
    }
}
