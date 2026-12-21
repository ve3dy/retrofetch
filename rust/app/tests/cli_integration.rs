//! End-to-end integration tests for the pure-Rust `retrofetch` CLI and `LiveTuiBackend`.

use std::fs;
use std::path::Path;
use std::process::Command;

use chrono::Utc;
use retrofetch_cli::table::{ColumnSpec, Justify, RichTable, wrap_console_line};
use retrofetch_cli::tui_backend::LiveTuiBackend;
use retrofetch_core::config::{
    Config, OverridesMap, TorrentMode, load_config, load_consoles_default,
};
use retrofetch_core::wantlist_cache::{CachedWantlist, save_cached};
use retrofetch_tui::backend::{
    BackendCmd, BackendEvent, SettingsValues, TorrentSetupChoice, TuiBackend,
};
use tempfile::TempDir;
use tokio::sync::mpsc;

fn retrofetch_bin() -> &'static str {
    env!("CARGO_BIN_EXE_retrofetch")
}

fn write_sandbox_config(root: &Path) -> std::path::PathBuf {
    let cfg_path = root.join("config.yml");
    let roms_root = root.join("roms");
    let bios_root = root.join("bios");
    let cache_dir = root.join("cache");
    let log_file = root.join("retrofetch.log");
    fs::create_dir_all(&roms_root).unwrap();
    fs::create_dir_all(&bios_root).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();
    let yaml = format!(
        "# User comment preserved\nroms_root: {}\nbios_root: {}\ncache_dir: {}\nlog_file: {}\ndefault_limit: 5\ntorrent_mode: disabled\n",
        roms_root.display(),
        bios_root.display(),
        cache_dir.display(),
        log_file.display(),
    );
    fs::write(&cfg_path, yaml).unwrap();
    cfg_path
}

#[test]
fn standalone_binary_version_and_help() {
    let out = Command::new(retrofetch_bin())
        .arg("--version")
        .output()
        .expect("run retrofetch --version");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("retrofetch {}", env!("CARGO_PKG_VERSION"))
    );

    let help = Command::new(retrofetch_bin())
        .output()
        .expect("run retrofetch with no args");
    assert_eq!(help.status.code(), Some(0));
    let help_str = String::from_utf8_lossy(&help.stdout);
    assert!(help_str.contains("consoles"));
    assert!(help_str.contains("download"));
    assert!(help_str.contains("handheld"));
    assert!(help_str.contains("tui"));
}

#[test]
fn init_verify_report_and_dry_run_end_to_end() {
    let dir = TempDir::new().unwrap();

    // 1. init --dir works from an empty temp directory outside repo CWD
    let init_dir = dir.path().join("workspace");
    let init_out = Command::new(retrofetch_bin())
        .current_dir(dir.path())
        .args(["init", "--dir", init_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(init_out.status.code(), Some(0));
    assert!(init_dir.join("config.yml").is_file());
    assert!(init_dir.join("overrides.yml").is_file());
    assert!(init_dir.join(".env.example").is_file());
    assert!(init_dir.join("consoles.yml").is_file());
    assert!(init_dir.join("dats/no-intro").is_dir());
    assert!(init_dir.join("dats/redump").is_dir());

    // 2. Second init without --force skips existing files
    let init_skip = Command::new(retrofetch_bin())
        .current_dir(dir.path())
        .args(["init", "--dir", init_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(init_skip.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&init_skip.stdout).contains("skip "));

    // 3. Sandbox config + cached wantlist + dummy NES ROM -> verify + report + download --dry-run
    let sandbox = dir.path().join("sandbox");
    fs::create_dir_all(&sandbox).unwrap();
    let cfg_path = write_sandbox_config(&sandbox);

    save_cached(
        &sandbox.join("cache"),
        &CachedWantlist {
            console: "nes".to_string(),
            titles: vec![
                "Super Mario Bros.".to_string(),
                "The Legend of Zelda".to_string(),
                "Metroid".to_string(),
            ],
            cached_at: Utc::now(),
            ttl_hours: 24,
        },
    )
    .unwrap();

    let nes_dir = sandbox.join("roms/nes");
    fs::create_dir_all(&nes_dir).unwrap();
    fs::write(
        nes_dir.join("Super Mario Bros. (World).nes"),
        b"not-a-valid-rom",
    )
    .unwrap();

    let verify_out = Command::new(retrofetch_bin())
        .current_dir(dir.path())
        .args([
            "verify",
            "--console",
            "nes",
            "--config",
            cfg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(verify_out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&verify_out.stdout).trim(),
        "nes: verified 0, mismatched 1"
    );
    assert!(nes_dir.join(".retrofetch-state.json").is_file());
    assert!(!nes_dir.join("..retrofetch-state.json.lock").exists());

    // 4. Report JSON stdout
    let rep_json = Command::new(retrofetch_bin())
        .current_dir(dir.path())
        .args([
            "report",
            "--format",
            "json",
            "--console",
            "nes",
            "--config",
            cfg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(rep_json.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&rep_json.stdout).unwrap();
    assert_eq!(parsed["consoles"][0]["shortname"], "nes");
    assert_eq!(parsed["consoles"][0]["unverified"], 1);

    // 5. Download dry-run from cached wantlist
    let dl_dry = Command::new(retrofetch_bin())
        .current_dir(dir.path())
        .args([
            "download",
            "--console",
            "nes",
            "--limit",
            "2",
            "--dry-run",
            "--no-torrent",
            "--no-refresh",
            "--no-report",
            "--config",
            cfg_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(dl_dry.status.code(), Some(0));
    let dl_txt = String::from_utf8_lossy(&dl_dry.stdout);
    assert!(dl_txt.contains("Console: nes (Class A) - selected: 2 games"));
    assert!(dl_txt.contains("  - Super Mario Bros."));
    assert!(dl_txt.contains("  - The Legend of Zelda"));

    // 6. TUI refuses non-TTY cleanly with exit code 2
    let tui_out = Command::new(retrofetch_bin())
        .current_dir(dir.path())
        .args(["tui", "--config", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(tui_out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&tui_out.stdout).contains("requires an interactive terminal"));
}

#[test]
fn rich_table_and_line_wrapping_handle_narrow_widths() {
    let mut table = RichTable::new(
        Some("Consoles"),
        vec![
            ColumnSpec::new("Shortname", Justify::Left, true),
            ColumnSpec::new("Name", Justify::Left, false),
            ColumnSpec::new("Class", Justify::Center, true),
        ],
    );
    table.add_row(vec![
        "nes".into(),
        "Nintendo Entertainment System".into(),
        "A".into(),
    ]);
    let rendered = table.render(34);
    assert!(rendered.contains("┏"));
    assert!(rendered.contains("Entertainme…") || rendered.contains("…"));

    let wrapped = wrap_console_line("SKIPPED: adam (Class E: very long description)", 24);
    assert!(wrapped.len() >= 2);
}

#[tokio::test]
async fn live_tui_backend_roundtrips_initial_preview_settings_coverage_and_verify() {
    let dir = TempDir::new().unwrap();
    let cfg_path = write_sandbox_config(dir.path());
    let cfg: Config = load_config(&cfg_path).unwrap();
    let consoles = load_consoles_default().unwrap();

    save_cached(
        &cfg.cache_dir,
        &CachedWantlist {
            console: "nes".to_string(),
            titles: vec!["Super Mario Bros. (World)".to_string()],
            cached_at: Utc::now(),
            ttl_hours: 24,
        },
    )
    .unwrap();

    let nes_dir = cfg.roms_root.join("nes");
    fs::create_dir_all(&nes_dir).unwrap();
    fs::write(
        nes_dir.join("Super Mario Bros. (World).nes"),
        b"wrong-bytes",
    )
    .unwrap();

    let backend = LiveTuiBackend::new(
        cfg.clone(),
        cfg_path.clone(),
        consoles,
        OverridesMap::new(),
        false,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();

    // LoadInitial
    backend
        .handle_cmd(BackendCmd::LoadInitial, tx.clone())
        .await;
    match rx.recv().await.unwrap() {
        BackendEvent::InitialData {
            consoles,
            needs_setup,
            torrent_missing,
            ..
        } => {
            assert!(!needs_setup);
            assert!(!torrent_missing);
            let nes = consoles.iter().find(|c| c.shortname == "nes").unwrap();
            assert!(nes.cache_fresh);
            assert_eq!(nes.target_count, 1);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // LoadWantlistPreview
    backend
        .handle_cmd(
            BackendCmd::LoadWantlistPreview {
                console: "nes".to_string(),
            },
            tx.clone(),
        )
        .await;
    match rx.recv().await.unwrap() {
        BackendEvent::WantlistPreviewLoaded {
            console,
            rows,
            cached,
            ..
        } => {
            assert_eq!(console, "nes");
            assert!(cached);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].region, "World");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // VerifyConsole
    backend
        .handle_cmd(
            BackendCmd::VerifyConsole {
                console: "nes".to_string(),
            },
            tx.clone(),
        )
        .await;
    match rx.recv().await.unwrap() {
        BackendEvent::VerifyFinished {
            console,
            verified,
            unverified,
            ..
        } => {
            assert_eq!(console, "nes");
            assert_eq!(verified, 0);
            assert_eq!(unverified, 1);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // LoadHistory & LoadCoverage
    backend
        .handle_cmd(BackendCmd::LoadHistory, tx.clone())
        .await;
    match rx.recv().await.unwrap() {
        BackendEvent::HistoryLoaded { rows } => {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].console, "nes");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    backend
        .handle_cmd(BackendCmd::LoadCoverage, tx.clone())
        .await;
    match rx.recv().await.unwrap() {
        BackendEvent::CoverageLoaded(snap) => {
            let nes = snap.rows.iter().find(|r| r.shortname == "nes").unwrap();
            assert_eq!(nes.unverified, 1);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // SaveSettings preserves user comment in config.yml
    let mut vals = SettingsValues::from_config(&cfg);
    vals.default_limit = 42;
    backend
        .handle_cmd(BackendCmd::SaveSettings(vals), tx.clone())
        .await;
    match rx.recv().await.unwrap() {
        BackendEvent::SettingsSaved(saved) => assert_eq!(saved.default_limit, 42),
        other => panic!("unexpected event: {other:?}"),
    }
    let raw_yaml = fs::read_to_string(&cfg_path).unwrap();
    assert!(raw_yaml.contains("# User comment preserved"));
    assert_eq!(load_config(&cfg_path).unwrap().default_limit, 42);

    // ApplyTorrentSetup rejects non-loopback URLs
    backend
        .handle_cmd(
            BackendCmd::ApplyTorrentSetup(TorrentSetupChoice::UseExistingLoopback(
                "http://example.com:8080".to_string(),
            )),
            tx.clone(),
        )
        .await;
    match rx.recv().await.unwrap() {
        BackendEvent::Error { context, .. } => assert_eq!(context, "Torrent Setup"),
        other => panic!("unexpected event: {other:?}"),
    }
    assert_eq!(
        load_config(&cfg_path).unwrap().torrent_mode,
        TorrentMode::Disabled
    );
}

#[test]
fn setup_check_json_and_unknown_only_validation() {
    let out = Command::new(retrofetch_bin())
        .args(["setup", "--check", "--json"])
        .output()
        .expect("run setup --check --json");
    // Exit 0 if all deps installed or 1 if any optional dep is missing; never 2.
    assert!(
        matches!(out.status.code(), Some(0) | Some(1)),
        "unexpected exit code: {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid setup json");
    assert_eq!(parsed["dependencies"].as_array().unwrap().len(), 3);
    assert_eq!(parsed["capabilities"].as_array().unwrap().len(), 3);

    let bad = Command::new(retrofetch_bin())
        .args(["setup", "--only", "nonexistent"])
        .output()
        .expect("run setup --only nonexistent");
    assert_eq!(bad.status.code(), Some(2));
}
