//! CLI command handlers providing full behavioral parity with Python `retrofetch/cli.py`
//! and `retrofetch/handheld.py`.

use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use retrofetch_core::config::{
    Config, ConsoleEntry, ConsoleOverride, ConsolesFile, default_library_root, is_supported_class,
    load_config, load_consoles_default, load_overrides, resolve_class_alias, resolve_config_path,
    resolve_data_path,
};
use retrofetch_core::coverage::{compute_coverage_from_consoles, filter_coverage_report};
use retrofetch_core::dat_fetch::bootstrap_dats;
use retrofetch_core::events::EventBus;
use retrofetch_core::ranker::resolve_download_set;
use retrofetch_core::report::{write_coverage_json, write_coverage_markdown};
use retrofetch_core::resources::{find_data_file, read_bundled_text};
use retrofetch_core::state::{GameStatus, TerminalOutcome, load_state};
use retrofetch_core::wantlist_cache::load_cached;
use retrofetch_sources::adapters::bios::BiosSource;
use retrofetch_sources::deps::{
    DependencyId, auto_install_all_missing, auto_install_dependency, inspect_dependencies,
};
use retrofetch_sources::handheld::{audit_local_library, inspect_device, transfer_library};
use retrofetch_sources::http::HttpClient;
use retrofetch_sources::orchestrator::{RunConsoleOptions, run_console};
use retrofetch_sources::registry::available_sources;
use retrofetch_sources::torrent::InstallProgressCallback;
use retrofetch_sources::wantlist_fetcher::get_or_fetch_wantlist_async;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::cli::{
    BiosArgs, ConsolesArgs, DownloadArgs, HandheldArgs, HandheldCommand, InitArgs, ReportArgs,
    SetupArgs, TuiArgs, VerifyArgs,
};
use crate::display::{setup_logging, spawn_live_listener, spawn_verbose_listener};
use crate::table::{ColumnSpec, Justify, RichTable, console_width, print_wrapped};
use crate::tui_backend::{LiveTuiBackend, verify_console_sync};

fn expand_tilde(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| path.to_path_buf());
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
}

fn load_consoles_or_err() -> Result<ConsolesFile, ExitCode> {
    load_consoles_default().map_err(|err| {
        println!("{err}");
        ExitCode::from(2)
    })
}

fn resolve_and_load_config(config_path: Option<&Path>) -> Result<(PathBuf, Config), ExitCode> {
    let resolved = resolve_config_path(config_path);
    match load_config(&resolved) {
        Ok(cfg) => Ok((resolved, cfg)),
        Err(err) => {
            print_wrapped(&format!("Config error: {err}"));
            Err(ExitCode::from(2))
        }
    }
}

fn load_optional_config(config_path: Option<&Path>) -> Result<Option<Config>, ExitCode> {
    if let Some(path) = config_path {
        let (_, cfg) = resolve_and_load_config(Some(path))?;
        return Ok(Some(cfg));
    }
    let default_path = resolve_config_path(None);
    if default_path.exists() {
        return Ok(load_config(&default_path).ok());
    }
    Ok(None)
}

fn resolve_console_entry<'a>(
    consoles: &'a ConsolesFile,
    shortname: &str,
) -> Option<&'a ConsoleEntry> {
    consoles.consoles.iter().find(|c| c.shortname == shortname)
}

fn select_console_entries<'a>(
    consoles: &'a ConsolesFile,
    console_name: Option<&str>,
) -> Result<Vec<&'a ConsoleEntry>, ExitCode> {
    if let Some(name) = console_name {
        match resolve_console_entry(consoles, name) {
            Some(entry) => Ok(vec![entry]),
            None => {
                println!("Unknown console: {name}");
                Err(ExitCode::from(2))
            }
        }
    } else {
        Ok(consoles.consoles.iter().collect())
    }
}

fn resolve_console_limit(
    limit: Option<usize>,
    override_cfg: Option<&ConsoleOverride>,
    default_limit: usize,
) -> usize {
    if let Some(l) = limit {
        return l;
    }
    if let Some(ov) = override_cfg
        && let Some(l) = ov.limit
    {
        return l;
    }
    default_limit
}

fn format_init_label(dest: &Path, cwd: Option<&Path>) -> String {
    if let Some(cwd_path) = cwd
        && dest.parent() == Some(cwd_path)
        && let Some(name) = dest.file_name().and_then(|s| s.to_str())
    {
        return name.to_string();
    }
    dest.display().to_string()
}

fn write_resource_file(resource_name: &str, dest: &Path) -> Result<bool, String> {
    if let Ok(src) = find_data_file(resource_name)
        && src.is_file()
    {
        fs::copy(&src, dest).map_err(|e| format!("failed to copy {resource_name}: {e}"))?;
        return Ok(true);
    }
    if let Some(embedded) = read_bundled_text(resource_name) {
        fs::write(dest, embedded).map_err(|e| format!("failed to write {resource_name}: {e}"))?;
        return Ok(true);
    }
    Ok(false)
}

pub fn run_init(args: InitArgs) -> ExitCode {
    let cwd = std::env::current_dir().ok();
    let (target_dir, cfg_dest, overrides_dest) = if let Some(cfg_path) = args.config {
        let resolved_cfg = expand_tilde(&cfg_path);
        let dir = args.directory.map(|d| expand_tilde(&d)).unwrap_or_else(|| {
            resolved_cfg
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        });
        let overrides = resolved_cfg.with_file_name("overrides.yml");
        (dir, resolved_cfg, overrides)
    } else {
        let dir = args
            .directory
            .map(|d| expand_tilde(&d))
            .unwrap_or_else(|| cwd.clone().unwrap_or_else(|| PathBuf::from(".")));
        let cfg = dir.join("config.yml");
        let overrides = dir.join("overrides.yml");
        (dir, cfg, overrides)
    };

    if let Err(err) = fs::create_dir_all(&target_dir) {
        println!("Failed to create directory {}: {err}", target_dir.display());
        return ExitCode::from(1);
    }
    if let Some(parent) = cfg_dest.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        println!("Failed to create directory {}: {err}", parent.display());
        return ExitCode::from(1);
    }

    let targets: [(PathBuf, &str); 3] = [
        (cfg_dest, "config.yml.example"),
        (overrides_dest, "overrides.yml.example"),
        (target_dir.join(".env.example"), ".env.example"),
    ];

    for (dest, resource_name) in targets {
        let label = format_init_label(&dest, cwd.as_deref());
        if dest.exists() && !args.force {
            println!("skip {label} already exists");
            continue;
        }
        match write_resource_file(resource_name, &dest) {
            Ok(true) => println!("created {label}"),
            Ok(false) => println!("warn {resource_name} not found; skipping {label}"),
            Err(err) => {
                println!("{err}");
                return ExitCode::from(1);
            }
        }
    }

    let dats_dir = target_dir.join("dats");
    if let Err(err) = bootstrap_dats(&dats_dir) {
        println!("Failed to bootstrap dats/: {err}");
        return ExitCode::from(1);
    }
    println!("ensured {}/ structure", dats_dir.display());

    let consoles_dst = target_dir.join("consoles.yml");
    if !consoles_dst.exists() {
        let label = format_init_label(&consoles_dst, cwd.as_deref());
        match write_resource_file("consoles.yml", &consoles_dst) {
            Ok(true) => println!("created {label}"),
            Ok(false) => {}
            Err(err) => {
                println!("{err}");
                return ExitCode::from(1);
            }
        }
    }

    ExitCode::SUCCESS
}

pub fn run_consoles(args: ConsolesArgs) -> ExitCode {
    let consoles = match load_consoles_or_err() {
        Ok(c) => c,
        Err(code) => return code,
    };

    let entries: Vec<&ConsoleEntry> = if let Some(target) = args.console_class {
        let upper = resolve_class_alias(&target);
        consoles
            .consoles
            .iter()
            .filter(|e| e.class.to_ascii_uppercase() == upper)
            .collect()
    } else if !args.show_all {
        consoles
            .consoles
            .iter()
            .filter(|e| is_supported_class(&e.class))
            .collect()
    } else {
        consoles.consoles.iter().collect()
    };

    let cfg = match load_optional_config(args.config.as_deref()) {
        Ok(c) => c,
        Err(code) => return code,
    };

    let mut columns = vec![
        ColumnSpec::new("Shortname", Justify::Left, true),
        ColumnSpec::new("Name", Justify::Left, false),
        ColumnSpec::new("Class", Justify::Center, true),
        ColumnSpec::new("Sources", Justify::Left, false),
    ];
    if cfg.is_some() {
        columns.push(ColumnSpec::new("Cached", Justify::Right, true));
        columns.push(ColumnSpec::new("Downloaded", Justify::Right, true));
    }

    let mut table = RichTable::new(Some("Configured Consoles"), columns);
    for entry in entries {
        let short = if entry.shortname.is_empty() {
            "?"
        } else {
            entry.shortname.as_str()
        };
        let name = if entry.display_name.is_empty() {
            short
        } else {
            entry.display_name.as_str()
        };
        let klass = if entry.class.is_empty() {
            "?"
        } else {
            entry.class.as_str()
        };
        let srcs = available_sources(entry, false, None);
        let sources_str = if srcs.is_empty() {
            "-".to_string()
        } else {
            srcs.join(", ")
        };

        let mut row = vec![
            short.to_string(),
            name.to_string(),
            klass.to_string(),
            sources_str,
        ];
        if let Some(config) = &cfg {
            let cached_str = load_cached(&config.cache_dir, short)
                .map(|c| c.titles.len().to_string())
                .unwrap_or_else(|| "-".to_string());
            let state = load_state(short, &config.roms_root);
            let downloaded_str = if state.games.is_empty() {
                "-".to_string()
            } else {
                let acquired_count = state
                    .games
                    .iter()
                    .filter(|g| {
                        g.outcome == Some(TerminalOutcome::Acquired)
                            || matches!(g.status, GameStatus::Acquired | GameStatus::Unverified)
                    })
                    .count();
                acquired_count.to_string()
            };
            row.push(cached_str);
            row.push(downloaded_str);
        }
        table.add_row(row);
    }

    println!("{}", table.render(console_width()));
    ExitCode::SUCCESS
}

fn spawn_signal_watcher(stop: CancellationToken) {
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    stop.cancel();
                }
                _ = async {
                    if let Some(s) = &mut sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    stop.cancel();
                }
            }
        }
        #[cfg(not(unix))]
        {
            if tokio::signal::ctrl_c().await.is_ok() {
                stop.cancel();
            }
        }
    });
}

pub async fn run_download(args: DownloadArgs) -> ExitCode {
    if let Some(lim) = args.limit
        && lim < 1
    {
        eprintln!("Invalid value for '--limit': Input should be greater than or equal to 1");
        return ExitCode::from(2);
    }
    let limit = args.limit.map(|v| v as usize);

    let (resolved_config_path, mut config) = match resolve_and_load_config(args.config.as_deref()) {
        Ok(v) => v,
        Err(code) => return code,
    };
    config.dry_run = args.dry_run;
    if let Some(extract) = args.effective_extract() {
        config.extract_archives = extract;
    }
    setup_logging(&config.log_file);

    let consoles = match load_consoles_or_err() {
        Ok(c) => c,
        Err(code) => return code,
    };

    let overrides = match load_overrides(&resolved_config_path.with_file_name("overrides.yml")) {
        Ok(o) => o,
        Err(err) => {
            println!("{err}");
            return ExitCode::from(2);
        }
    };

    let entries = match select_console_entries(&consoles, args.console.as_deref()) {
        Ok(e) => e,
        Err(code) => return code,
    };

    let use_live = !args.verbose && !args.dry_run && std::io::stdout().is_terminal();
    let stop_token = CancellationToken::new();
    spawn_signal_watcher(stop_token.clone());

    let http_client = HttpClient::new().ok();
    let dats_dir = resolve_data_path("dats").ok();
    let refresh = args.effective_refresh();
    let write_report = args.effective_write_report();
    let mut exit_code: u8 = 0;

    for entry in entries {
        let short = if entry.shortname.is_empty() {
            "?"
        } else {
            entry.shortname.as_str()
        };
        let klass = if entry.class.is_empty() {
            "?"
        } else {
            entry.class.as_str()
        };
        if !is_supported_class(klass) {
            let reason = entry
                .skip_reason
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("out of scope");
            print_wrapped(&format!("SKIPPED: {short} (Class {klass}: {reason})"));
            continue;
        }

        let override_cfg = overrides.get(short);
        let per_limit = resolve_console_limit(limit, override_cfg, config.default_limit);

        let (ranked_titles, _) = get_or_fetch_wantlist_async(
            entry,
            override_cfg,
            &config,
            None,
            refresh,
            http_client.clone(),
        )
        .await;
        let wantlist = resolve_download_set(&ranked_titles, override_cfg, per_limit);

        println!(
            "Console: {short} (Class {klass}) - selected: {} games",
            wantlist.len()
        );
        for title in wantlist.iter().take(5) {
            println!("  - {title}");
        }
        if wantlist.len() > 5 {
            println!("  ... and {} more", wantlist.len() - 5);
        }

        let report = if use_live && !wantlist.is_empty() {
            let bus = EventBus::default();
            let handle = spawn_live_listener(short.to_string(), wantlist.len(), bus.subscribe());
            let opts = RunConsoleOptions::new()
                .with_allow_torrent(!args.no_torrent)
                .with_dry_run(config.dry_run)
                .with_dats_dir(dats_dir.as_deref())
                .with_event_bus(Some(&bus))
                .with_stop_token(Some(&stop_token))
                .with_http_client(http_client.clone());
            let rep = run_console(entry, &wantlist, &config, &consoles, opts).await;
            drop(bus);
            let _ = handle.await;
            rep
        } else if args.verbose {
            let bus = EventBus::default();
            let handle = spawn_verbose_listener(bus.subscribe());
            let opts = RunConsoleOptions::new()
                .with_allow_torrent(!args.no_torrent)
                .with_dry_run(config.dry_run)
                .with_dats_dir(dats_dir.as_deref())
                .with_event_bus(Some(&bus))
                .with_stop_token(Some(&stop_token))
                .with_http_client(http_client.clone());
            let rep = run_console(entry, &wantlist, &config, &consoles, opts).await;
            drop(bus);
            let _ = handle.await;
            rep
        } else {
            let opts = RunConsoleOptions::new()
                .with_allow_torrent(!args.no_torrent)
                .with_dry_run(config.dry_run)
                .with_dats_dir(dats_dir.as_deref())
                .with_stop_token(Some(&stop_token))
                .with_http_client(http_client.clone());
            run_console(entry, &wantlist, &config, &consoles, opts).await
        };

        if !args.dry_run {
            if let Some(err) = report.error {
                println!("{short} error: {err}");
                exit_code = 1;
            } else {
                println!(
                    "{short}: attempted={} acquired={} failed={} unverified={} cancelled={}",
                    report.attempted,
                    report.acquired,
                    report.failed,
                    report.unverified,
                    report.cancelled
                );
                if report.failed > 0 {
                    exit_code = 1;
                }
            }
        }
        if stop_token.is_cancelled() {
            println!("stopped by signal; rerun to resume");
            exit_code = 130;
            break;
        }
    }

    if !args.dry_run {
        if write_report {
            let cov = compute_coverage_from_consoles(&consoles, &config.roms_root);
            let out_path = std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("coverage.md");
            match write_coverage_markdown(&cov, &out_path) {
                Ok(written) => println!("Report: {}", written.display()),
                Err(err) => {
                    println!("Failed to write report: {err}");
                    return ExitCode::from(1);
                }
            }
        }
        if exit_code != 0 {
            return ExitCode::from(exit_code);
        }
    }

    ExitCode::SUCCESS
}

pub async fn run_bios(args: BiosArgs) -> ExitCode {
    if let Some(lim) = args.limit
        && lim < 1
    {
        eprintln!("Invalid value for '--limit': Input should be greater than or equal to 1");
        return ExitCode::from(2);
    }
    let limit = args.limit.map(|v| v as usize);

    let (_, config) = match resolve_and_load_config(args.config.as_deref()) {
        Ok(v) => v,
        Err(code) => return code,
    };
    setup_logging(&config.log_file);

    let consoles = match load_consoles_or_err() {
        Ok(c) => c,
        Err(code) => return code,
    };
    if resolve_console_entry(&consoles, &args.console).is_none() {
        println!("Unknown console: {}", args.console);
        return ExitCode::from(2);
    }

    let source = BiosSource::new();
    let catalog = match source.list_files(&args.console).await {
        Ok(c) => c,
        Err(err) => {
            println!("BIOS unavailable for {}: {}", args.console, err.message);
            return ExitCode::from(2);
        }
    };

    let files: Vec<_> = match limit {
        Some(n) if n > 0 => catalog.files.into_iter().take(n).collect(),
        _ => catalog.files,
    };
    if files.is_empty() {
        println!("No BIOS files found for {}", catalog.console);
        return ExitCode::from(1);
    }

    let target = config.bios_root.join(&catalog.console);
    println!(
        "BIOS: {} - {} file(s) -> {}",
        catalog.console,
        files.len(),
        target.display()
    );
    for bios_file in files.iter().take(10) {
        println!("  - {} [{}]", bios_file.filename, bios_file.source);
    }
    if files.len() > 10 {
        println!("  ... and {} more", files.len() - 10);
    }
    if args.dry_run {
        println!("Dry run: no BIOS files downloaded.");
        return ExitCode::SUCCESS;
    }

    match source
        .download(&catalog.console, &config.bios_root, limit, None)
        .await
    {
        Ok(paths) => {
            println!(
                "BIOS complete: {} file(s) in {}",
                paths.len(),
                target.display()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            println!("BIOS download failed: {}", err.message);
            ExitCode::from(1)
        }
    }
}

pub fn run_verify(args: VerifyArgs) -> ExitCode {
    let (_, config) = match resolve_and_load_config(args.config.as_deref()) {
        Ok(v) => v,
        Err(code) => return code,
    };
    setup_logging(&config.log_file);

    let consoles = match load_consoles_or_err() {
        Ok(c) => c,
        Err(code) => return code,
    };
    let entries = match select_console_entries(&consoles, args.console.as_deref()) {
        Ok(e) => e,
        Err(code) => return code,
    };

    for entry in entries {
        if !is_supported_class(&entry.class) {
            continue;
        }
        let target_dir = config.roms_root.join(&entry.shortname);
        if !target_dir.exists() {
            continue;
        }
        match verify_console_sync(&entry.shortname, &consoles, &config) {
            Ok((verified, mismatched)) => {
                println!(
                    "{}: verified {}, mismatched {}",
                    entry.shortname, verified, mismatched
                );
            }
            Err(msg) => {
                println!("{msg}");
            }
        }
    }

    ExitCode::SUCCESS
}

pub fn run_report(args: ReportArgs) -> ExitCode {
    let fmt = args.format.trim().to_ascii_lowercase();
    if fmt != "markdown" && fmt != "json" {
        println!(
            "Invalid format: {} (expected 'markdown' or 'json')",
            args.format
        );
        return ExitCode::from(2);
    }

    let (_, config) = match resolve_and_load_config(args.config.as_deref()) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let consoles = match load_consoles_or_err() {
        Ok(c) => c,
        Err(code) => return code,
    };

    if let Some(name) = args.console.as_deref()
        && resolve_console_entry(&consoles, name).is_none()
    {
        println!("Unknown console: {name}");
        return ExitCode::from(2);
    }

    let mut cov = compute_coverage_from_consoles(&consoles, &config.roms_root);
    if let Some(name) = args.console.as_deref() {
        cov = filter_coverage_report(&cov, name);
    }

    if fmt == "json" {
        match write_coverage_json(&cov, args.output.as_deref()) {
            Ok(rendered) => {
                if let Some(out) = args.output {
                    println!("Report written: {}", out.display());
                } else {
                    println!("{rendered}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                println!("Failed to write report: {err}");
                ExitCode::from(1)
            }
        }
    } else {
        let out_path = args.output.unwrap_or_else(|| PathBuf::from("coverage.md"));
        match write_coverage_markdown(&cov, &out_path) {
            Ok(written) => {
                println!("Report written: {}", written.display());
                ExitCode::SUCCESS
            }
            Err(err) => {
                println!("Failed to write report: {err}");
                ExitCode::from(1)
            }
        }
    }
}

pub async fn run_tui_cmd(args: TuiArgs) -> ExitCode {
    if !std::io::stdout().is_terminal() {
        println!("retrofetch tui requires an interactive terminal");
        return ExitCode::from(2);
    }
    if std::env::var_os("MSYSTEM").is_some_and(|v| !v.is_empty()) {
        println!("MSYS2 / MinGW is not supported. Use Windows Terminal or a native POSIX shell.");
        return ExitCode::from(2);
    }
    if std::env::var_os("PSEDIT").is_some_and(|v| !v.is_empty()) {
        println!("PowerShell ISE is not supported. Use Windows Terminal.");
        return ExitCode::from(2);
    }

    let resolved_raw = expand_tilde(&resolve_config_path(args.config.as_deref()));
    let resolved_config_path = std::path::absolute(&resolved_raw).unwrap_or(resolved_raw);

    let consoles = match load_consoles_or_err() {
        Ok(c) => c,
        Err(code) => return code,
    };

    let overrides_path = resolved_config_path.with_file_name("overrides.yml");
    let overrides = match load_overrides(&overrides_path) {
        Ok(o) => o,
        Err(err) => {
            println!("{err}");
            return ExitCode::from(2);
        }
    };

    let first_run = !resolved_config_path.exists();
    let cfg = if first_run {
        let library_root = default_library_root();
        let cfg_parent = resolved_config_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let bios_root = library_root
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("BIOS");
        serde_json::from_value::<Config>(serde_json::json!({
            "roms_root": library_root,
            "bios_root": bios_root,
            "cache_dir": cfg_parent.join("cache"),
            "log_file": cfg_parent.join("retrofetch.log"),
        }))
        .expect("default TUI Config construction failed")
    } else {
        match load_config(&resolved_config_path) {
            Ok(c) => {
                setup_logging(&c.log_file);
                c
            }
            Err(err) => {
                println!("{err}");
                return ExitCode::from(2);
            }
        }
    };

    let backend = Arc::new(LiveTuiBackend::new(
        cfg,
        resolved_config_path,
        consoles,
        overrides,
        first_run,
    ));

    let code = match retrofetch_tui::run_tui(backend).await {
        Ok(rc) => rc,
        Err(err) => {
            eprintln!("TUI error: {err}");
            1
        }
    };

    if code == 2 && first_run {
        println!("Setup cancelled. Run `retrofetch tui` again when ready.");
    }
    let clamped = match code {
        0 => 0u8,
        1 => 1u8,
        2 => 2u8,
        _ => 1u8,
    };
    ExitCode::from(clamped)
}

fn emit_json(value: &Value) {
    match serde_json::to_string_pretty(value) {
        Ok(s) => println!("{s}"),
        Err(err) => println!("{{\"error\": \"{}\"}}", err),
    }
}

fn format_cli_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn print_dependency_table(report: &retrofetch_sources::deps::DependencyReport) {
    let width = console_width();
    let mut dep_table = RichTable::new(
        Some(format!("Retrofetch Dependencies ({})", report.platform)),
        vec![
            ColumnSpec::new("Dependency", Justify::Left, true),
            ColumnSpec::new("Status", Justify::Left, true),
            ColumnSpec::new("Details", Justify::Left, false),
        ],
    );
    for dep in &report.dependencies {
        dep_table.add_row(vec![
            dep.name.clone(),
            if dep.installed {
                "ready".to_string()
            } else {
                "missing".to_string()
            },
            dep.detail.clone(),
        ]);
    }
    println!("{}", dep_table.render(width));

    let mut cap_table = RichTable::new(
        Some("Built-In Capabilities".to_string()),
        vec![
            ColumnSpec::new("Capability", Justify::Left, true),
            ColumnSpec::new("Status", Justify::Left, true),
            ColumnSpec::new("Details", Justify::Left, false),
        ],
    );
    for cap in &report.capabilities {
        cap_table.add_row(vec![
            cap.name.clone(),
            if cap.available {
                "enabled".to_string()
            } else {
                "standard".to_string()
            },
            cap.detail.clone(),
        ]);
    }
    println!("{}", cap_table.render(width));
}

pub async fn run_setup(args: SetupArgs) -> ExitCode {
    let explicit_qb = args
        .config
        .as_deref()
        .map(|p| expand_tilde(&resolve_config_path(Some(p))))
        .or_else(|| {
            let def = expand_tilde(&resolve_config_path(None));
            def.exists().then_some(def)
        })
        .and_then(|p| load_config(&p).ok())
        .and_then(|cfg| cfg.qbittorrent_path);

    if let Some(raw_only) = args.only.as_deref()
        && DependencyId::parse(raw_only).is_none()
    {
        let msg =
            format!("Unknown dependency '{raw_only}'. Expected one of: qbittorrent, rar, adb");
        if args.json {
            emit_json(&json!({ "error": msg }));
        } else {
            println!("{msg}");
        }
        return ExitCode::from(2);
    }

    let report = inspect_dependencies(explicit_qb.as_deref());
    if args.check {
        if args.json {
            match serde_json::to_value(&report) {
                Ok(v) => emit_json(&v),
                Err(err) => emit_json(&json!({ "error": err.to_string() })),
            }
        } else {
            print_dependency_table(&report);
            if report.all_ready() {
                println!("All optional runtime dependencies are ready.");
            } else {
                println!(
                    "{} missing dependency(s). Run `retrofetch setup` to auto-install.",
                    report.missing_count()
                );
            }
        }
        return if report.all_ready() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }

    let last_pct = Arc::new(std::sync::Mutex::new((String::new(), 101u64)));
    let quiet_json = args.json;
    let progress_cb: InstallProgressCallback = Arc::new(move |stage, done, total| {
        if quiet_json {
            return;
        }
        let pct = total
            .filter(|&t| t > 1)
            .map(|t| (done.saturating_mul(100) / t).min(100))
            .unwrap_or(101);
        let mut guard = last_pct.lock().unwrap_or_else(|e| e.into_inner());
        let stage_changed = guard.0 != stage;
        let bucket_changed = pct <= 100 && (pct / 10 != guard.1 / 10 || pct == 100);
        if stage_changed || bucket_changed {
            guard.0.clear();
            guard.0.push_str(stage);
            guard.1 = pct;
            if let Some(t) = total
                && t > 1
            {
                println!(
                    "  -> {stage} {pct}% ({} / {})",
                    format_cli_bytes(done),
                    format_cli_bytes(t)
                );
            } else {
                println!("  -> {stage}");
            }
        }
    });

    let mut had_error = false;
    let mut results_json = Vec::new();

    if let Some(raw_only) = args.only.as_deref() {
        let dep_id = DependencyId::parse(raw_only).expect("validated above");
        if !args.json {
            println!("Setting up {}…", dep_id.display_name());
        }
        match auto_install_dependency(dep_id, explicit_qb.as_deref(), Some(progress_cb)).await {
            Ok(path) => {
                if !args.json {
                    println!("  [ok] {} -> {}", dep_id.display_name(), path.display());
                }
                results_json.push(json!({
                    "id": dep_id.as_str(),
                    "status": "ok",
                    "path": path,
                }));
            }
            Err(err) => {
                had_error = true;
                if !args.json {
                    println!("  [error] {}: {}", dep_id.display_name(), err.message);
                }
                results_json.push(json!({
                    "id": dep_id.as_str(),
                    "status": "error",
                    "error": err.message,
                }));
            }
        }
    } else {
        if !args.json {
            println!("Checking & auto-installing missing Retrofetch dependencies…");
        }
        let outcomes = auto_install_all_missing(explicit_qb.as_deref(), Some(progress_cb)).await;
        if outcomes.is_empty() && !args.json {
            println!("All runtime dependencies are already installed.");
        }
        for (dep_id, res) in outcomes {
            match res {
                Ok(path) => {
                    if !args.json {
                        println!("  [ok] {} -> {}", dep_id.display_name(), path.display());
                    }
                    results_json.push(json!({
                        "id": dep_id.as_str(),
                        "status": "ok",
                        "path": path,
                    }));
                }
                Err(err) => {
                    had_error = true;
                    if !args.json {
                        println!("  [error] {}: {}", dep_id.display_name(), err.message);
                    }
                    results_json.push(json!({
                        "id": dep_id.as_str(),
                        "status": "error",
                        "error": err.message,
                    }));
                }
            }
        }
    }

    let final_report = inspect_dependencies(explicit_qb.as_deref());
    if args.json {
        emit_json(&json!({
            "installed": results_json,
            "report": final_report,
        }));
    } else {
        println!();
        print_dependency_table(&final_report);
    }

    if had_error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

pub fn run_handheld(args: HandheldArgs) -> ExitCode {
    match args.command {
        HandheldCommand::Inspect(inspect) => match inspect_device(&inspect.serial) {
            Ok(val) => {
                emit_json(&val);
                ExitCode::SUCCESS
            }
            Err(err) => {
                emit_json(&json!({ "error": err.to_string() }));
                ExitCode::from(2)
            }
        },
        HandheldCommand::Transfer(xfer) => {
            match transfer_library(
                &xfer.serial,
                &xfer.source,
                &xfer.destination,
                xfer.headroom_gib,
                !xfer.apply,
            ) {
                Ok(report) => {
                    emit_json(&report);
                    if report.get("status").and_then(Value::as_str) == Some("blocked") {
                        ExitCode::from(1)
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => {
                    emit_json(&json!({ "error": err.to_string() }));
                    ExitCode::from(2)
                }
            }
        }
        HandheldCommand::Audit(audit) => match audit_local_library(&audit.source) {
            Ok(report) => {
                emit_json(&report);
                let errors = report
                    .get("error_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if errors > 0 {
                    ExitCode::from(1)
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(err) => {
                emit_json(&json!({ "error": err.to_string() }));
                ExitCode::from(2)
            }
        },
    }
}
