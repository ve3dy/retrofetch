# Design System — Retrofetch TUI

## Mode & Visual Direction

**Mode:** Operate (high-density terminal workstation for curating, verifying, and downloading retro game libraries).

**Direction — "Archival Instrument":**
Inspired by precision hardware test benches and modern terminal command centers (Helix, Lazygit, Yazi, btop). Quiet dark neutral layers establish clear spatial depth (navigation rail vs. active workspace vs. contextual footer), while a single crisp **amber-gold** accent marks active focus and queued selections, paired with restrained semantic indicators for verification and transfer health. Zero decorative ASCII art banners, zero rainbow gradients, zero gratuitous spinners or pulsing borders.

---

## Color Tokens

Retrofetch detects terminal color capability (`NO_COLOR`, `COLORTERM=truecolor|24bit`, `TERM_PROGRAM=Apple_Terminal`) and selects the exact matching tier:

| Token | Role | TrueColor (`Rgb`) | 256-Color (`Indexed`) | 16-Color / Fallback |
| --- | --- | --- | --- | --- |
| `bg.canvas` | Main workspace background | `Reset` (inherits terminal bg) | `Reset` | `Reset` |
| `bg.rail` | Sidebar / panel elevated surface | `#14181F` `(20, 24, 31)` | `234` | `Reset` |
| `bg.selection` | Active focused row / item | `#243044` `(36, 48, 68)` | `237` | `DarkGray` |
| `bg.modal` | Modal / overlay surface | `#181D26` `(24, 29, 38)` | `235` | `Black` |
| `border.subtle` | Inactive pane dividers | `#2F394A` `(47, 57, 74)` | `238` | `DarkGray` |
| `border.focus` | Focused pane / active input | `#E5A93B` `(229, 169, 59)` | `179` | `Yellow` |
| `fg.primary` | Primary titles & data | `#E6EDF5` `(230, 237, 245)` | `254` | `White` |
| `fg.secondary` | Metadata, paths, column headers | `#93A1B5` `(147, 161, 181)` | `247` | `Gray` |
| `fg.muted` | Disabled / unavailable consoles, hints | `#5C677A` `(92, 103, 122)` | `241` | `DarkGray` |
| `accent.primary` | Active focus, queued star `★`, keycap badges | `#E5A93B` `(229, 169, 59)` | `179` | `Yellow` |
| `accent.info` | Active transfer bar, region/source tag | `#4FA8E8` `(79, 168, 232)` | `74` | `Cyan` |
| `status.verified` | DAT-verified ROM (`✓`) | `#4CC38A` `(76, 195, 138)` | `78` | `Green` |
| `status.unverified` | Acquired without DAT / mismatch (`~`) | `#E0A546` `(224, 165, 70)` | `179` | `Yellow` |
| `status.failed` | Failed / error (`✗`) | `#E56B6F` `(229, 107, 111)` | `167` | `Red` |
| `status.cancelled` | Cancelled / paused (`‖`) | `#8B94A6` `(139, 148, 166)` | `245` | `Gray` |

**Contrast & Accessibility Rules:**
- Every status indicator pairs a distinct ASCII/Unicode glyph (`✓`, `~`, `✗`, `★`, `↓`, `‖`, `·`) with its color token so information survives `NO_COLOR` and monochrome terminals.
- Never paint a noisy opaque background over the terminal's own background on the main canvas (`Reset`) — only elevate modals, focused rows, and subtle header/footer strips.

---

## Spatial Architecture & Chrome

Every screen shares a consistent 3-band shell (no jarring layout jumps when switching views):

1. **Top Command Bar (1 line):**
   - Left: `RETROFETCH` + active view breadcrumb (e.g. `Home`, `NES · Catalog`, `Transfers`, `Coverage`, `BIOS`, `History`, `Settings`).
   - Right: Live pills only when relevant — `[★ N queued]`, `[↓ M active · 12.4 MB/s]`, `[Ctrl+K Search]`, `[Ctrl+P Commands]`.
2. **Primary Workspace (fill height):**
   - Responsive structural layout:
     - **Wide (`width >= 100`):** Two-column master-detail where applicable (e.g. Home: 30-col Console Rail + right Preview/Stats Pane; Transfers: Active Transfers + Live Throughput Sparkline on top, Event/Completion Log below).
     - **Compact (`width < 100`):** Automatically collapses secondary rail or stacks vertically so narrow splits and 80×24 terminals never clip columns or overflow.
   - Single-line thin box borders (`BorderType::Rounded` on focused/modal blocks, `BorderType::Plain` on secondary panes) — border color carries focus state cleanly (`border.focus` vs `border.subtle`).
3. **Bottom Keybind Bar (1 line):**
   - Compact, contextual keycap-action pairs styled as `key` (`accent.primary` bold) + `action` (`fg.secondary`), separated by generous 2-space rhythm, adapting to the active screen and input focus mode.

---

## Screen Inventory & Functional Craft

1. **Home (Console Command Center):**
   - Left Rail: Instant fuzzy-filterable console list (grouped or filtered by class `A/B/C/All`, showing availability dot, shortname, display name, `[★N]` queued badge, and local count).
   - Right Pane: Live cache-first Wantlist Preview (virtualized viewport, `★` queued indicators, status badges, cache freshness metadata, and quick actions to browse `Enter`, refresh `r`, or jump to queue `d`).
   - All cache reads happen off the UI thread (zero synchronous disk I/O during cursor highlight).
2. **Catalog / Wantlist Browser (`WantlistScreen`):**
   - Virtualized `Table` over 10k+ entries ($O(\text{visible rows})$ per frame) with columns: `[Q]` checkbox (`★`/`·`), `Rank`, `Title`, `Region`, `Status`, `Source`.
   - Inline instant fuzzy filter (`/`) via `frizbee`, persistent sort cycling (`s`: Rank → Title → Status → Queued), `Space` toggle (preserving insertion/rank order, never clobbering user order), `Ctrl+A` / `Ctrl+U` bulk queue/clear matching rows, `Enter` to review & start queue, `r` force refresh.
3. **Omni-Search Overlay (`Ctrl+K`, replaces stale GlobalSearch):**
   - Instant cross-console fuzzy search across all cached wantlists (plus indication of uncached consoles and `R` to warm cache), displaying console pill, title, and live local status (`✓ Verified`, `~ Unverified`, `★ Queued`, `✗ Failed`).
   - `Space` toggles queue in-place; `Enter` jumps straight into that console's catalog with the exact title selected and scrolled into view.
4. **Command Palette (`Ctrl+P`):**
   - Fuzzy-searchable action launcher across every screen and utility (Browse Console, Review Queue, Live Transfers, BIOS Manager, Library History, Coverage Dashboard, Settings, Verify Library, Refresh Catalogs, Help).
5. **Live Transfers Dashboard (`F6` / `d`):**
   - Supports concurrent/queued multi-console transfer sessions.
   - Top summary strip: aggregate speed, ETA, active/completed/failed/unverified counters, plus a real-time throughput **Sparkline** sampled from a ring buffer at 250ms ticks.
   - Active Transfers list: per-item `Gauge` bar, provider badge, speed, bytes/total, phase (`downloading`, `verifying`, `extracting`).
   - Recent Outcomes feed: monotonically indexed ring buffer (zero pointer/ID reuse bugs) with honest verification badges.
   - Controls: `p` pause/resume, `c` cancel (opens safe Cancel Confirm modal), `Esc` return to browsing while transfers keep running in background.
6. **Download Confirmation Modal:**
   - Summarizes queued games grouped by console, destination root, archive extraction mode, torrent mode, and estimated action count before starting transfers (`Enter` confirm / `Esc` back).
7. **BIOS Manager (`b`):**
   - Console selector + interactive file checklist (`Space` toggle individual BIOS files, `a` toggle all, `Enter` download selected into `bios_root/<console>/`) with inline live transfer progress.
8. **Library History & State Inspector (`h`):**
   - Virtualized table of persisted `.retrofetch-state.json` entries across all consoles with debounced instant filter, status filter chips (`All` / `Verified` / `Unverified` / `Failed` / `Cancelled`), and `v` re-verify selected console against DATs.
9. **Coverage Dashboard (`C`):**
   - Per-console completion `LineGauge` bars, class totals, status breakdown, failed-game drilldown, and one-key export (`m` Markdown, `j` JSON).
10. **Settings Editor (`,`):**
    - Structured form over `config.yml` (`roms_root`, `bios_root`, `cache_dir`, `default_limit`, `max_concurrent_downloads`, `max_game_size_gb`, `extract_archives`, `torrent_mode`, `qbittorrent_url`, `region_priority`).
    - Saves losslessly via `yaml-edit` (preserving comments and formatting).
    - Inline **`DirPicker` modal** (`Tab`/`Enter` on path fields) for pure terminal directory browsing — works seamlessly over SSH/tmux without `tkinter`.
11. **First-Run Setup Wizard & Torrent Setup Prompt:**
    - Clean step-by-step guided setup when `config.yml` does not exist, using the native `DirPicker` modal for `roms_root` and `bios_root`.
    - Torrent Setup overlay when `torrent_mode: managed` detects missing qBittorrent (continue HTTP-only / switch to existing loopback / disable torrent).
12. **Contextual Help Overlay (`?`) & Cancel Confirmation Modal:**
    - Centered `Clear` + `Rounded` bordered modals with strict key/mouse capture (no event leak to underlying screen).

---

## Interaction & Input Standards

- **Universal movement:** `↑`/`↓` and `k`/`j` move selection; `PageUp`/`PageDown` and `Ctrl+U`/`Ctrl+D` page; `Home`/`End` and `g`/`G` jump bounds; `←`/`→` or `h`/`l` switch panes/tabs.
- **Filter mode separation:** Pressing `/` enters input mode (focus border shifts to `accent.primary`, cursor shown via `frame.set_cursor_position`); `Enter` confirms and moves focus to filtered results; `Esc` exits filter or clears it cleanly.
- **Mouse completeness:** `LayoutHitMap` recorded each frame routes left-click (select row, focus pane, activate tab/button), double-click (open console / confirm), and scroll wheel (scroll table/list under cursor) accurately.
- **Windows & terminal safety:** Strictly filter `KeyEventKind::Press`; RAII terminal guard + chained panic hook always disables mouse capture, bracketed paste, leaves alternate screen, and disables raw mode cleanly.
