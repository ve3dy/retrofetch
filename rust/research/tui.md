# Rust TUI Framework & Companion Crate Research (`rust/research/tui.md`)

> Verified against crates.io API metadata, docs.rs, and official repositories as of **2026-12-21** (target toolchain: `rustc 1.100.1`).

---

## Executive Recommendation

Use **Ratatui `0.30.2`** with its built-in **Crossterm `0.29.0`** backend (`ratatui-crossterm 0.1.2`), paired with:

- **Fuzzy matching:** `frizbee 0.13.0` (MIT, zero required deps, SIMD Smith-Waterman, typo-resistant) — or `nucleo-matcher 0.3.1` if you want exact Helix-style Unicode casefolding/normalization and accept **MPL-2.0**.
- **Text input:** `tui-input 0.15.6` (MIT, single-line search/config/path inputs, already targets `ratatui 0.30.2` + `crossterm 0.29.0`). Add `ratatui-textarea 0.9.5` only if multi-line editing is needed (do **not** use legacy `tui-textarea 0.7.0`).
- **Unicode width/graphemes:** `unicode-width 0.2.3` + `unicode-segmentation 1.14.0` (already aligned with `ratatui-core 0.1.2` and `tui-input 0.15.6`).
- **Optional polish:** `tachyonfx 0.25.3` with `default-features = false, features = ["std"]` (skips the `anpa` DSL parser) for subtle modal fades/toast transitions.
- **Directory browser / modal overlays / virtualized 10k+ tables:** build lightweight, domain-specific widgets directly on `ratatui` primitives (`Table` with manual viewport slicing, `Clear` + centered `Block`, `Sparkline`, `Gauge`, `Scrollbar`). Optionally pull `tui-tree-widget 0.24.1` if the directory browser needs collapsible trees.

This combination matches every Retrofetch screen (`home`, `wantlist`, `global_search`, `download_progress`, `download_confirm`, `cancel_confirm`, `config_editor`, `coverage`, `bios`, `state`, `setup`, `torrent_setup`, `help`) with a single `crossterm 0.29` dependency, full keyboard + mouse control, minimal compile weight, and clean MIT/Apache-2.0 licensing (if choosing `frizbee`).

---

## 1. TUI Framework Comparison (Late 2026)

| Framework | Latest Version (Date) | MSRV / Ed. | License | Backend / Deps | Rendering & State Model | Pros for Retrofetch | Cons / Traps for Retrofetch |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **`ratatui`** | `0.30.2` (`2026-06-19`) | `1.88.0` / 2024 | MIT | Modular: `ratatui-core 0.1.2`, `ratatui-widgets 0.3.2`, `ratatui-crossterm 0.1.2` (`crossterm ^0.29` or `^0.28`), optional `ratatui-termina 0.1.0` | Immediate-mode buffer diffing; app owns event loop & state | Best ecosystem (`tui-input`, `ratatui-textarea`, `tachyonfx`, `tui-tree-widget`); built-in `Table`, `Sparkline`, `Gauge`, `Scrollbar`, `Clear`; deterministic frame cost once sliced; battle-tested cross-platform | No built-in virtual table iterator in `0.30.2` (must slice rows manually); no built-in focus manager/modal stack (small helper needed); must manage extra terminal modes (mouse/paste/kitty) on exit/panic |
| **`tuirealm`** *(note crate name, not `tui-realm`)* | `4.1.0` (`2026-05-02`) | `1.88` / 2024 | MIT | `ratatui ^0.30`, `crossterm ^0.29`, optional `tokio`/`tokio-util`/`async-trait` (`async-ports`) | Elm/React-style component framework layered over Ratatui | Built-in focus/mount/subscribe model and async event ports; tracks Ratatui 0.30 | Extra indirection & trait boilerplate; virtualized 10k-row tables and custom sparkline dashboards still drop back to Ratatui widgets; `tui-realm` 404s on crates.io |
| **`iocraft`** | `0.9.7` (`2026-12-08`) | — / 2021 | MIT OR Apache-2.0 | Own renderer + `crossterm ^0.29` (`event-stream`), `taffy ^0.5.2`, `unicode-width ^0.1.13` | Declarative React-like hooks (`element!`, `#[component]`) with Taffy flexbox | Actively maintained; ergonomic flexbox layout and stateful components | Independent renderer — cannot reuse Ratatui widgets (`Sparkline`, `tui-input`, `ratatui-textarea`, `tachyonfx`); pins `unicode-width ^0.1.13` (splits with `0.2.x` crates); smaller ecosystem for complex dashboards |
| **`cursive`** | `0.21.1` (`2024-08-03`) | — / 2021 | MIT | `crossterm ^0.28.1` (default), `unicode-width ^0.1`, `crossbeam-channel ^0.5`, `lazy_static ^1` | Retained view tree with callbacks | Fast for simple dialog/form apps out of the box | **Stale** (no release since Aug 2024); **hard version conflict** with `crossterm 0.29` and `unicode-width 0.2`; weak fit for live sparklines/high-frequency progress dashboards |
| **`ftui`** *(FrankenTUI)* | `0.11.1` (`2026-11-26`) | — / 2024 | **`LicenseRef-MIT-OpenAI-Anthropic-Rider`** | Multi-crate (`ftui-core`, `ftui-runtime`, `ftui-widgets`, etc.) | Ground-up TUI kernel with `TerminalWriter` / RAII `TerminalSession` | Interesting engineering (inline mode, one-writer rule, RAII cleanup) | **License blocker**: non-OSI MIT rider explicitly prohibits use, distribution, testing, or derivative works by/for OpenAI, Anthropic, and their affiliates/contractors/agents; API explicitly WIP |
| **`revue`** | `3.19.0` (`2026-12-10`) | `1.95` / 2021 | MIT | Large feature matrix (optional `tree-sitter-*`, `reqwest`, `sysinfo`, `image`) | Vue-style framework with CSS styling | CSS-like theming appeals to Textual users | Very high churn (198 versions, ~165k LOC in `3.19.0`), tiny adoption (single-digit downloads on latest patch), high MSRV (`1.95`), steep maintenance risk |

**Sources:**
- [ratatui on crates.io](https://crates.io/api/v1/crates/ratatui/versions?per_page=2) · [ratatui.rs](https://ratatui.rs) · [github.com/ratatui/ratatui](https://github.com/ratatui/ratatui) · [Alternatives | Ratatui](https://ratatui.rs/ecosystem/alternatives/)
- [tuirealm on crates.io](https://crates.io/api/v1/crates/tuirealm/versions?per_page=3) · [github.com/veeso/tui-realm](https://github.com/veeso/tui-realm)
- [iocraft on crates.io](https://crates.io/api/v1/crates/iocraft/versions?per_page=5) · [github.com/ccbrown/iocraft](https://github.com/ccbrown/iocraft)
- [cursive on crates.io](https://crates.io/api/v1/crates/cursive/versions?per_page=5) · [github.com/gyscos/cursive](https://github.com/gyscos/cursive)
- [ftui on crates.io](https://crates.io/api/v1/crates/ftui/versions?per_page=2) · [FrankenTUI LICENSE](https://raw.githubusercontent.com/Dicklesworthstone/frankentui/main/LICENSE) · [docs.frankentui.com](https://docs.frankentui.com/)
- [revue on crates.io](https://crates.io/api/v1/crates/revue/versions?per_page=2) · [github.com/hawk90/revue](https://github.com/hawk90/revue)

---

## 2. Companion Crates for Ratatui `0.30.2`

### Terminal Backend

| Crate | Version (Date) | MSRV | License | Notable Features | Notes |
| --- | --- | --- | --- | --- | --- |
| **`crossterm`** | `0.29.0` (`2025-04-05`) | `1.63.0` | MIT | Default: `bracketed-paste`, `events`, `windows`, `derive-more`. Optional: `event-stream` (`futures-core`), `osc52` (`base64`), `use-dev-tty` (`filedescriptor`, `rustix/process`), `serde` | Recommended default. **Use `ratatui::crossterm` re-export** or match `0.29` exactly so only one `crossterm` major version compiles. |
| **`termina`** *(via `ratatui-termina`)* | `ratatui-termina 0.1.0` (`2026-06-19`) / `termina 0.4.0` (`2026-08-31`) | `1.88.0` / `1.71` | MIT / `MIT OR MPL-2.0` | `event-stream`, `windows-legacy` | **Version trap**: `ratatui-termina 0.1.0` pins `termina ^0.3`, **not** `0.4.0`. Too new for Retrofetch's primary backend; revisit after maturity. |

Sources: [crossterm on crates.io](https://crates.io/api/v1/crates/crossterm/versions?per_page=5) · [ratatui-termina on crates.io](https://crates.io/api/v1/crates/ratatui-termina/versions?per_page=2) · [termina on crates.io](https://crates.io/api/v1/crates/termina/versions?per_page=2) · [Backends | Ratatui](https://ratatui.rs/concepts/backends/) · [v0.30.2 Highlights](https://ratatui.rs/highlights/v0302/)

### Fuzzy Matching (10k+ Catalog Items)

| Crate | Version (Date) | MSRV | License | Required Deps | Pros | Cons |
| --- | --- | --- | --- | --- | --- | --- |
| **`frizbee`** *(Recommended)* | `0.13.0` (`2026-08-13`) | `1.89.0` | **MIT** | None (only optional `serde ^1.0`) | SIMD Smith-Waterman with affine gaps; optional typo resistance; actively maintained in 2026; adopted by `skim 5.9` and `television`; permissive MIT | Newer API surface than `nucleo-matcher`; benchmark with Retrofetch's actual No-Intro/Redump title corpus (especially punctuation/parenthetical tags) |
| **`nucleo-matcher`** | `0.3.1` (`2024-02-20`) | — | **MPL-2.0** | `memchr ^2.5`, optional `unicode-segmentation ^1.10` | Proven Helix engine; full Unicode casefolding & normalization; reusable `Matcher` buffer; companion threaded `nucleo 0.5.0` (`2024-04-02`) | **MPL-2.0** (weak copyleft, requires file-level compliance if modified); no release since early 2024 (stable but dormant) |
| **`skim`** | `5.9.0` (`2026-10-27`) | `1.91` | MIT | Huge: `ratatui`, `ratatui-image`, `image`, `tokio`, `portable-pty`, `mimalloc`, `nix`, `clap`, etc. | Full drop-in fuzzy finder TUI (uses `frizbee` internally via default feature) | **Way too heavy** as a matching library; pulls `crossterm >=0.0.0`, `mimalloc`, `nix`, and CLI deps; incompatible with custom Retrofetch multi-column table UI |
| **`fuzzy-matcher`** | `0.3.7` (`2020-10-04`) | — | MIT | Minimal | Historic standard | **Avoid**: unmaintained since 2020; ASCII-only case insensitivity/bonus scoring; significantly slower than `frizbee`/`nucleo-matcher` |

Sources: [frizbee on crates.io](https://crates.io/api/v1/crates/frizbee/versions?per_page=2) · [github.com/saghen/frizbee](https://github.com/saghen/frizbee) · [nucleo-matcher on crates.io](https://crates.io/api/v1/crates/nucleo-matcher/versions?per_page=2) · [github.com/helix-editor/nucleo](https://github.com/helix-editor/nucleo) · [skim on crates.io](https://crates.io/api/v1/crates/skim/versions?per_page=2) · [fuzzy-matcher on crates.io](https://crates.io/api/v1/crates/fuzzy-matcher/versions?per_page=5)

### Text Input

| Crate | Version (Date) | MSRV | License | Key Deps | Recommendation |
| --- | --- | --- | --- | --- | --- |
| **`tui-input`** | `0.15.6` (`2026-12-11`) | — | MIT | `ratatui ^0.30.2` (`default-features = false, features = ["crossterm"]`), `crossterm ^0.29.0`, `unicode-width ^0.2.3`, `unicode-segmentation ^1.14` | **Use for single-line inputs** (global search bar, wantlist filter, config editor fields, path bar). Minimal (1,158 LOC), actively updated. |
| **`ratatui-textarea`** | `0.9.5` (`2026-11-28`) | `1.86.0` | MIT | `ratatui-core ^0.1.1`, `ratatui-widgets ^0.3.1`, optional `ratatui-crossterm ^0.1.1`, `regex`, `serde` | Official Ratatui successor to `tui-textarea`. **Use only if multi-line editing** (e.g., raw YAML/override editor) is required. |
| **`tui-textarea`** | `0.7.0` (`2024-10-22`) | `1.56.1` | MIT | `ratatui ^0.29.0`, `crossterm ^0.28` | **Do not use** — superseded by `ratatui-textarea 0.9.x`; causes duplicate `ratatui`/`crossterm` versions. |

Sources: [tui-input on crates.io](https://crates.io/api/v1/crates/tui-input/versions?per_page=5) · [ratatui-textarea on crates.io](https://crates.io/api/v1/crates/ratatui-textarea/versions?per_page=2) · [github.com/ratatui/ratatui-textarea](https://github.com/ratatui/ratatui-textarea) · [tui-textarea on crates.io](https://crates.io/api/v1/crates/tui-textarea/versions?per_page=2)

### Effects, Unicode, & UI Helpers

| Crate | Version (Date) | MSRV | License | Key Features / Deps | Notes |
| --- | --- | --- | --- | --- | --- |
| **`tachyonfx`** | `0.25.3` (`2026-12-05`) | — | MIT | Default: `["std", "dsl"]` (`anpa ^0.13.0`). Optional: `sendable`, `wasm`. Uses `ratatui-core ^0.1.2` (`default-features = false`) | Optional shader-like cell effects. Disable `dsl` if only authoring transitions in Rust. Minor internal dep note: uses `compact_str ^0.10` while `ratatui-core 0.1.2` uses `compact_str ^0.9`. |
| **`unicode-width`** | `0.2.3` (`2026-10-28`) | `1.66` | MIT OR Apache-2.0 | Default: `["cjk"]` | Exact column-width calculation for truncation and cursor placement. |
| **`unicode-segmentation`** | `1.14.0` (`2026-12-08`) | `1.85.0` | MIT OR Apache-2.0 | Optional: `no_std` | Grapheme-cluster boundaries for safe editing/slicing of international ROM titles. |
| **`tui-tree-widget`** | `0.24.1` (`2026-08-09`) | `1.86` | MIT | — | Optional widget if the directory browser needs collapsible tree nodes. |
| **`tui-scrollbar`** | `0.2.8` (`2026-09-24`) | `1.88.0` | MIT OR Apache-2.0 | `crossterm_0_29` (default: none) | Optional fractional-thumb scrollbar; Ratatui's built-in `Scrollbar` is already included in `ratatui-widgets`. |

Sources: [tachyonfx on crates.io](https://crates.io/api/v1/crates/tachyonfx/versions?per_page=5) · [unicode-width on crates.io](https://crates.io/api/v1/crates/unicode-width/versions?per_page=5) · [unicode-segmentation on crates.io](https://crates.io/api/v1/crates/unicode-segmentation/versions?per_page=5) · [tui-tree-widget on crates.io](https://crates.io/api/v1/crates/tui-tree-widget/versions?per_page=2) · [tui-scrollbar on crates.io](https://crates.io/api/v1/crates/tui-scrollbar/versions?per_page=2)

---

## 3. Recommended `Cargo.toml` (Late 2026 Compatible Set)

```toml
[dependencies]
# Disable default-features to skip `widget-calendar` (and its `time` dependency).
ratatui = { version = "0.30.2", default-features = false, features = [
    "crossterm_0_29",
    "layout-cache",
    "macros",
    "underline-color",
] }

# Optional: only declare explicitly if you need `event-stream` or `osc52`.
# Otherwise import `ratatui::crossterm` to guarantee a single crossterm version.
crossterm = { version = "0.29.0", features = ["event-stream"] }

# Fuzzy matching (pick ONE):
frizbee = "0.13.0" # MIT, zero required deps, SIMD Smith-Waterman
# nucleo-matcher = "0.3.1" # MPL-2.0, Helix Unicode matcher

# Text input:
tui-input = { version = "0.15.6", default-features = false, features = ["ratatui-crossterm"] }
# Optional, only if adding a multi-line YAML/overrides editor:
# ratatui-textarea = { version = "0.9.5", default-features = false, features = ["crossterm"] }

# Unicode correctness (matching transitive versions):
unicode-width = "0.2.3"
unicode-segmentation = "1.14.0"

# Optional polish (skip `dsl` to avoid pulling `anpa`):
# tachyonfx = { version = "0.25.3", default-features = false, features = ["std"] }

# Optional collapsible directory browser:
# tui-tree-widget = "0.24.1"
```

---

## 4. Key Ratatui `0.30.x` API Changes

1. **Modular workspace (`ratatui 0.30.0`, `2025-12-26`):**
   - Split into `ratatui-core`, `ratatui-widgets`, `ratatui-crossterm`, `ratatui-macros`, and optional backends (`ratatui-termion`, `ratatui-termwiz`, and `ratatui-termina` added in `0.30.2`).
   - Application crates continue importing from `ratatui` (which re-exports core/widgets/backend). Reusable widget crates should depend on `ratatui-core` directly.
2. **Multi-version Crossterm feature flags:**
   - `ratatui` exposes `crossterm_0_28` and `crossterm_0_29`. Default on `ratatui-crossterm` is `["crossterm_0_29", "underline-color"]`. If both features end up enabled in the graph, the latest version wins.
3. **`ratatui::run()` lifecycle helper:**
   - `pub fn run<F, R>(f: F) -> R where F: FnOnce(&mut DefaultTerminal) -> R` wraps `init()` → closure → `restore()`.
   - Use `init()` / `try_init()` + `restore()` / `try_restore()` when custom terminal flags (mouse capture, bracketed paste, keyboard enhancement) or RAII guards surround the closure.
4. **`Frame` API (`ratatui-core 0.1.2`):**
   - Use `frame.area()` (`size()` is deprecated).
   - Use `frame.set_cursor_position((x, y))` (`set_cursor(x, y)` is deprecated).
   - Do **not** mix `Frame::set_cursor_position` with `Terminal::show_cursor` / `hide_cursor` / `set_cursor_position`.
   - `frame.count()` is available for frame-driven animation/debugging.
5. **`WidgetRef` breaking change:**
   - `WidgetRef` no longer has a blanket `impl Widget`. Implement `Widget for &MyWidget` instead.
   - `Frame::render_widget_ref()` / `render_stateful_widget_ref()` require enabling the `unstable-widget-ref` feature and importing `ratatui::widgets::FrameExt`.
6. **MSRV & Edition:**
   - `ratatui 0.30.2` requires Rust `1.88.0` and uses Edition `2024` (fully satisfied by `rustc 1.100.1`).

Sources: [v0.30.0 Highlights](https://ratatui.rs/highlights/v030/) · [v0.30.2 Highlights](https://ratatui.rs/highlights/v0302/) · [BREAKING-CHANGES.md](https://github.com/ratatui/ratatui/blob/main/BREAKING-CHANGES.md) · [ratatui::run](https://docs.rs/ratatui/latest/ratatui/fn.run.html) · [ratatui_core::terminal::Frame](https://docs.rs/ratatui-core/0.1.2/ratatui_core/terminal/struct.Frame.html)

---

## 5. Architecture Notes for Retrofetch's Requirements

- **10k+ row virtualized tables (`wantlist`, `global_search`):**
  - `Table::new(rows, widths)` collects the entire row iterator into a `Vec<Row>` every frame in `ratatui 0.30.2` (`Table::lazy_rows` from [PR #2668](https://github.com/ratatui/ratatui/pull/2668) is not in `0.30.2`).
  - **Pattern:** maintain `scroll_offset: usize` and `selected: Option<usize>` in app state; slice only `visible = items[scroll_offset..end]` where `end = (scroll_offset + inner_height).min(items.len())`; pass a viewport-relative `TableState` (`offset = 0`, `selected = selected.map(|i| i - scroll_offset)`); drive `ScrollbarState::new(items.len()).position(scroll_offset)` separately. Frame cost stays $O(\text{viewport\_height})$.
- **Instant fuzzy search:**
  - Keep a reusable matcher instance (`frizbee` or `nucleo-matcher`) and pre-normalized candidate strings. For 10k–50k ROM titles, matching takes sub-millisecond to low-millisecond time `[INFERENCE]`; still run updates off the render loop (e.g., dedicated worker task/channel with generation IDs) so stale results never overwrite newer keystrokes — mirroring Retrofetch's existing stale-fetch contract.
- **Live download progress dashboard with sparklines:**
  - Combine `Gauge` / `LineGauge` per active transfer, `Sparkline` backed by a fixed-size ring buffer of bytes/sec samples (sampled at e.g. 250–500 ms ticks, not every chunk), and bounded `tokio::sync::mpsc` event batching so high-speed downloads never saturate terminal redraws.
- **Modal overlays (`download_confirm`, `cancel_confirm`, `help`, `setup`):**
  - Render `Clear` over a centered `Rect` (using `Layout::flex(Flex::Center)`), then draw the modal `Block` and content. Gate key/mouse dispatch in the central app controller via a screen/modal stack so clicks/keys cannot leak behind the modal.
- **Directory browser (`setup`, `config_editor`):**
  - A simple scrollable `List`/`Table` of `std::fs::read_dir` entries (sorted dirs-first, breadcrumb header, manual path bar with `tui-input`, async/bounded directory reads for slow network mounts) covers all needs without heavy deps. Use `tui-tree-widget 0.24.1` only if collapsible multi-level expansion is desired.

---

## 6. Cross-Platform Caveats & Concrete Pitfalls

1. **Duplicate key events on Windows (ConPTY / Windows Terminal):**
   - Crossterm emits both `KeyEventKind::Press` and `KeyEventKind::Release` (and `Repeat`) on Windows. **Always filter `if key.kind != KeyEventKind::Press { continue; }`** (or `event.is_key_press()`), otherwise every keypress triggers twice (double navigation, double toggles, double deletes).
2. **Incomplete cleanup on exit / panic when using extra terminal modes:**
   - `ratatui::init()` / `restore()` handle raw mode and alternate screen, **not** `EnableMouseCapture`, `EnableBracketedPaste`, or `PushKeyboardEnhancementFlags` (see [Discussion #1637](https://github.com/ratatui/ratatui/discussions/1637)).
   - Wrap terminal setup in a dedicated RAII guard (`impl Drop`) **and** chain a panic hook installed *before* entering raw mode that executes: `DisableMouseCapture`, `DisableBracketedPaste`, `PopKeyboardEnhancementFlags` (only if pushed), `Show` cursor, `LeaveAlternateScreen`, `disable_raw_mode()`. Make sure the restore sequence ignores individual errors so later steps still run, and register `SIGINT`/`SIGTERM` handling so abrupt termination also restores the terminal.
3. **Dual `crossterm` major versions in `Cargo.lock`:**
   - Pulling any crate that pins `crossterm 0.28` (e.g., `cursive 0.21.1` or `tui-textarea 0.7.0`) alongside `ratatui 0.30.2` (`crossterm 0.29`) creates separate event queues and raw-mode trackers — causing lost inputs and corrupted terminal restoration. Verify with `cargo tree -d` / `cargo tree -i crossterm`.
4. **macOS `Terminal.app` color & keyboard limitations:**
   - `Terminal.app` lacks 24-bit TrueColor (`Color::Rgb` renders inaccurately or quantized oddly) and does **not** support the Kitty keyboard enhancement protocol (`Shift+Enter`/`Ctrl+Enter` arrive as plain `Enter`). Check `COLORTERM` (`truecolor` / `24bit`) and `TERM_PROGRAM == "Apple_Terminal"` to fall back cleanly to 256-color (`Color::Indexed`) or 16-color ANSI themes.
   - `Ctrl+1..3` without Kitty keyboard protocol collide with plain digits / `Ctrl+Space` across many terminals (`crossterm#727`). Avoid binding critical shortcuts to `Ctrl+<digit>`.
5. **macOS `use-dev-tty` edge cases:**
   - Enabling `crossterm`'s `use-dev-tty` feature has known initialization failures in some macOS terminals (e.g., Ghostty, `ratatui#2014`). Leave it disabled unless you specifically need to drive a TUI with redirected stdin.
6. **Linux `tmux` caveats:**
   - `tmux` defaults to an ESC delay that makes pressing `Esc` to close Retrofetch modals feel sluggish unless `escape-time` is low (users should know to set `set -sg escape-time 10` or `0`), and mouse/truecolor require `set -g mouse on` and `terminal-features` / `RGB` passthrough.
   - Modern terminals (**Ghostty**, **Kitty**, **iTerm2**, **Windows Terminal**) support 24-bit color and enhanced keyboard/mouse protocols cleanly.
7. **Mouse scroll vs. click hit-testing:**
   - Immediate-mode widgets don't retain bounding boxes after `render()`. Store the exact computed `Rect`s (table body, scrollbar, tabs, buttons, modal bounds) during `render()` into a `LayoutHitMap` struct so mouse clicks/wheel events route accurately on the next event tick — and always use `frame.area()` rather than cached resize event dimensions.
8. **Mouse selection / copy friction:**
   - With `EnableMouseCapture`, native terminal drag-select requires holding `Shift` (macOS/Linux) or `Shift`/`Alt` (Windows Terminal). Document this or provide explicit keyboard yank/copy actions (optionally via `crossterm`'s `osc52` feature, which works over SSH too).
9. **License hygiene:**
   - Avoid `ftui` (`LicenseRef-MIT-OpenAI-Anthropic-Rider`).
   - Flag `nucleo-matcher` (`MPL-2.0`) vs. `frizbee` (`MIT`) explicitly if Retrofetch intends a pure MIT/Apache-2.0 dependency tree.