# Retrofetch Rust Dependency Research (December 2026)

Target toolchain: **`rustc 1.100.1`** (macOS, Linux, Windows). All crate versions, MSRV, editions, feature flags, and dependencies below were verified against live `crates.io` API metadata, `docs.rs` rustdoc JSON, and upstream repositories as of **2026-12-21**.

---

## Summary Table (Python → Rust Mapping)

| Area | Python (`pyproject.toml`) | Recommended Rust Crate(s) | Exact Version (Published) | MSRV / Edition | License |
| --- | --- | --- | --- | --- | --- |
| HTTP client | `httpx[http2]>=0.27` | `reqwest` | `0.13.5` (2026-09-08) | `1.85` / 2021 | MIT OR Apache-2.0 |
| Browser TLS/H2 impersonation | `curl-cffi>=0.7`, `cloudscraper>=1.2.71` | `wreq` + `wreq-util` *(feature-gated)* | `0.16.5` (2026-11-25) / `0.2.1` (2026-11-10) | `1.98` / 2024 | Apache-2.0 |
| TLS crypto provider (`reqwest`) | *(OpenSSL/curl)* | `rustls` + `ring` | `0.23.49` (2026-12-11) / `0.17.14` (2025-03-11) | `1.66` / 2021 | Apache-2.0/ISC/MIT |
| HTML parsing | `selectolax>=0.3` | `scraper` | `0.29.0` (2026-10-21) | — / 2024 | ISC |
| ZIP archives | `zipfile` (stdlib) | `zip` | `9.10.0` (2026-12-18) | `1.89` / 2024 | MIT |
| 7z archives | `py7zr>=0.21` | `sevenz-rust2` | `0.29.0` (2026-12-20) | `1.93` / 2024 | Apache-2.0 |
| RAR archives | `rarfile>=4.0` | External CLI (`unrar`/`unar`/`bsdtar`/`7z`) | — | — | Avoids UnRAR license taint |
| Typed YAML config (read) | `pydantic>=2.0` + `ruamel.yaml>=0.18` | `serde` + `serde-saphyr` | `1.0.230` (2026-12-08) / `3.1.0` (2026-12-13) | `1.89` / 2024 | MIT OR Apache-2.0 |
| Comment-preserving YAML (write) | `ruamel.yaml>=0.18` | `yaml-edit` | `0.3.6` (2026-10-31) | `1.70` / 2021 | Apache-2.0 |
| XML / DAT parsing | stdlib XML | `quick-xml` | `0.43.0` (2026-12-20) | `1.86` / 2024 | MIT |
| Checksums / hashing | `zlib.crc32`, `hashlib` | `crc32fast`, `sha1`, `md-5`, `hex` | `1.5.6`, `0.11.0`, `0.11.0`, `0.4.3` | `1.85` / 2024 (`sha1`/`md-5`) | MIT OR Apache-2.0 |
| CLI args | `typer>=0.12.4` | `clap` | `4.6.10` (2026-11-24) | `1.85` / 2024 | MIT OR Apache-2.0 |
| Progress / tables | `rich>=13.0` | `indicatif`, `comfy-table` | `0.18.6` (2026-07-01), `8.0.1` (2026-09-25) | `1.85` / `1.88` | MIT |
| Async & parallel | `asyncio` / threads | `tokio`, `tokio-util`, `futures-util`, `rayon` | `1.55.0`, `0.7.20`, `0.3.34`, `1.12.0` | `1.85` / `1.80` | MIT / Apache-2.0 |
| File locking | `fcntl`/`msvcrt` | `std::fs::File::lock` (Rust 1.89+) | stdlib | `1.89` | — |

---

## 1. HTTP + Browser TLS / HTTP/2 Impersonation

### 1.1 `reqwest` — `0.13.5` (Default HTTP Client)
- **URLs:** [crates.io/crates/reqwest](https://crates.io/crates/reqwest) · [docs.rs/reqwest](https://docs.rs/reqwest) · [github.com/seanmonstar/reqwest](https://github.com/seanmonstar/reqwest) · [v0.13.0 release notes](https://github.com/seanmonstar/reqwest/releases/tag/v0.13.0)
- **Published:** 2026-09-08 · **MSRV:** `1.85.0` · **Edition:** `2021` · **License:** MIT OR Apache-2.0
- **Default features in `0.13.5`:** `["default-tls", "charset", "http2", "system-proxy"]` where `default-tls = ["rustls"]` and `rustls = ["__rustls-aws-lc-rs", "dep:rustls-platform-verifier", "__rustls"]`.
- **Key features to enable explicitly:** `http2`, `stream`, `cookies`, `gzip`, `brotli`, `deflate`, `charset`, `system-proxy`, and **`rustls-no-provider`** (instead of `rustls` — see trap below).
- **Optional:** `zstd` (note: pulls C `zstd` via `tower-http/decompression-zstd`), `json`, `socks`.

> **CRITICAL Trap — `reqwest 0.13` defaults to `aws-lc-rs` (NOT `ring` or `native-tls`):**
> `reqwest 0.13.0` switched its default TLS backend from `native-tls` to `rustls` backed by **`aws-lc-rs`** (`aws-lc-sys`). That forces C/C++/ASM compilation requiring **CMake, NASM, and clang** on Windows and breaks musl cross-compilation ([reqwest#2937](https://github.com/seanmonstar/reqwest/issues/2937), [aws-lc-rs Windows guide](https://aws.github.io/aws-lc-rs/requirements/windows)).
>
> **Recommended pure-friendly config (`ring` backend):**
> ```toml
> reqwest = { version = "0.13.5", default-features = false, features = [
>     "rustls-no-provider",
>     "http2",
>     "stream",
>     "cookies",
>     "gzip",
>     "brotli",
>     "deflate",
>     "charset",
>     "system-proxy",
> ] }
> rustls = { version = "0.23.49", default-features = false, features = ["ring", "std", "tls12", "logging"] }
> ```
> **Runtime panic trap ([reqwest#2924](https://github.com/seanmonstar/reqwest/issues/2924)):** With `rustls-no-provider`, you **must** install the provider at startup before building any client, or it panics with `No provider set`:
> ```rust
> let _ = rustls::crypto::ring::default_provider().install_default();
> ```
> Note on `ring 0.17.14` (2025-03-11, MSRV `1.66.0`, [crates.io/crates/ring](https://crates.io/crates/ring)): compiles C + prebuilt assembly via `cc` — **no CMake, no NASM, no Perl needed** on Windows/macOS/Linux.

---

### 1.2 `wreq` `0.16.5` + `wreq-util` `0.2.1` (BoringSSL Chrome/Browser Impersonation)
- **Successor to `rquest`:** All versions of `rquest` on crates.io are **yanked** (`max_version: 0.0.0`, `yanked: true`, [crates.io/crates/rquest](https://crates.io/crates/rquest)). Use `wreq` instead.
- **URLs:** [crates.io/crates/wreq](https://crates.io/crates/wreq) · [docs.rs/wreq/0.16.5](https://docs.rs/wreq/0.16.5/wreq/) · [github.com/0x676e67/wreq](https://github.com/0x676e67/wreq) · [crates.io/crates/wreq-util](https://crates.io/crates/wreq-util) · [docs.rs/wreq-util/0.2.1](https://docs.rs/wreq-util/0.2.1/wreq_util/)
- **Published:** `wreq 0.16.5` (2026-11-25) · `wreq-util 0.2.1` (2026-11-10)
- **MSRV / Edition:** **`1.98` / 2024** on crates.io (`wreq`'s `main` branch already targets `1.100` — fine on `rustc 1.100.1`). Note `crates.io` `max_version` still displays legacy pre-reset pre-releases (`6.0.0-rc.31` / `3.0.0-rc.14`); pin `0.16.5` and `0.2.1` explicitly.
- **License:** Apache-2.0
- **`wreq 0.16.5` features:**
  - `default = ["webpki-roots", "tokio-rt"]` (**note:** HTTP/2 is built-in in `0.16.5`; `main` branch later adds an explicit default `http2` feature flag).
  - Enable: `cookies` (optionally `cookies-psl`), `stream`, `gzip`, `brotli`, `deflate`, `zstd`, `system-proxy`.
  - **`prefix-symbols`:** Prefixes BoringSSL symbols in `libcrypto`/`libssl` to prevent linker collisions with `openssl-sys` on **Linux/Android** ([cloudflare/boring#197](https://github.com/cloudflare/boring/issues/197)).
- **`wreq-util 0.2.1` features:** `default = ["emulation"]`, optional `emulation-compression`, `emulation-serde`, `tokio-rt`, `compio-rt`, `tower-delay`.

#### Build Dependencies (`btls` `0.5.6` / `btls-sys` `0.5.6`)
`wreq 0.16.5` unconditionally depends on `btls 0.5.6` + `btls-sys 0.5.6` ([crates.io/crates/btls-sys](https://crates.io/crates/btls-sys)), whose build-dependencies are `bindgen ^0.72.0` (`runtime`), `cmake ^0.1.58`, `fs_extra ^1.3.0`, and `fslock ^0.2`. It compiles BoringSSL from vendored C/C++/ASM source (~401k lines total).

Per upstream [`wreq/.github/compilation-guide/build.yml`](https://raw.githubusercontent.com/0x676e67/wreq/main/.github/compilation-guide/build.yml) and [BoringSSL `BUILDING.md`](https://boringssl.googlesource.com/boringssl/+/main/BUILDING.md):
| Platform | Required Host Build Tools |
| --- | --- |
| **Linux** (GNU / musl) | `build-essential cmake perl pkg-config libclang-dev musl-tools` (plus cross-compilers for non-host targets; `CFLAGS_aarch64_unknown_linux_gnu=-D__ARM_ARCH=8` for aarch64 cross) |
| **Windows** (MSVC) | `cmake`, `strawberryperl`, `pkgconfiglite`, `llvm` (libclang for bindgen), **`nasm`** (BoringSSL `CMakeLists.txt` enables `ASM_NASM` on x86/x86_64 Windows). Static CRT example uses `RUSTFLAGS="-C target-feature=+crt-static"`. |
| **macOS** (x86_64 / arm64) | Homebrew: `cmake pkg-config llvm` |

> **CRITICAL API Trap — `wreq-util 0.2.1` README is STALE!**
> Both `wreq` and `wreq-util` READMEs show `.emulation(Emulation::Chrome147)`, **which does NOT exist in `wreq-util 0.2.1`**. Per `docs.rs` rustdoc JSON for `wreq-util 0.2.1`:
> - **`Emulation`** ([`struct.Emulation.html`](https://docs.rs/wreq-util/0.2.1/wreq_util/struct.Emulation.html)) is a **struct** with only `Emulation::builder()`, `Emulation::random()`, and `Emulation::weighted_random()`.
> - **`Profile`** ([`enum.Profile.html`](https://docs.rs/wreq-util/0.2.1/wreq_util/enum.Profile.html)) is the **enum** implementing `IntoEmulation` — variants include `Chrome100`..`Chrome149`, `Edge101`..`Edge148`, `Opera116`..`Opera131`, `Firefox109`..`Firefox151`, `Safari15_3`..`Safari26_4`, `OkHttp3_9`..`OkHttp5`.
> - **`Platform`** ([`enum.Platform.html`](https://docs.rs/wreq-util/0.2.1/wreq_util/enum.Platform.html)) has variants `Windows`, `MacOS`, `Linux`, `Android`, `IOS`.

#### Verified `wreq 0.16.5` API Surface
- **Client & Emulation:** `Client::builder().emulation(Profile::Chrome149)` (or `Emulation::builder()...`), `.default_headers(HeaderMap)`, `.orig_headers(OrigHeaderMap)` (preserves HTTP/1 header casing — unlike `hyper`/`http`!), `.cookie_store(true)`, `.redirect(redirect::Policy::limited(10) | Policy::none() | Policy::custom(...))`, `.gzip(true)`, `.brotli(true)`, `.deflate(true)`, `.zstd(true)`, `.timeout(...)`, `.read_timeout(...)`, `.connect_timeout(...)`.
- **Per-request overrides (`RequestBuilder`):** `.header(k, v)`, `.headers(map)`, `.orig_headers(map)`, `.default_headers(bool)`, `.redirect(policy)`, `.emulation(t)`, `.timeout(...)`, `.read_timeout(...)`, `.version(...)`.
- **Streaming downloads (`Response`):** `resp.bytes_stream()` (requires `stream` feature), `resp.content_length()`, `resp.status()`, `resp.headers()`, `resp.uri()`, `resp.error_for_status()`, `resp.text_with_charset(...)`.

### 1.3 Pure-Rust / Lighter Alternatives Evaluated
- **`cyper` `0.9.0`** (2026-06-01; `0.10.0-beta.1` in beta, [crates.io/crates/cyper](https://crates.io/crates/cyper)): `compio` + `hyper` client (supports `rustls`/`native-tls`, `http2`, `http3`, `stream`). No browser TLS/H2 fingerprint impersonation.
- **`nyquest` `0.5.0`** (2026-10-18, [crates.io/crates/nyquest](https://crates.io/crates/nyquest)): Platform-native `NSURLSession` / `WinHTTP`. Small ecosystem (~20k total downloads), no Linux Chrome fingerprint parity, different TLS behavior across OSes.
- **`impit` `0.1.0`** (2025-01-10, [crates.io/crates/impit](https://crates.io/crates/impit)): Placeholder crate ("Parking space for a better package"), 12 lines of Rust — do not use.
- **Recommendation:** Use **`reqwest 0.13.5`** (`rustls-no-provider` + `ring`) as the default client everywhere (no CMake/NASM/Perl/libclang required), and put **`wreq 0.16.5` + `wreq-util 0.2.1`** behind an optional Cargo feature (e.g., `impersonate`, enabled by default on release builds where CI installs BoringSSL build tools) so local contributors without NASM/libclang can still build and test core logic quickly.
- **Note vs Python `cloudscraper`:** Like `curl-cffi`, `wreq` handles TLS/JA3/JA4/HTTP/2 fingerprint impersonation only — it does **not** solve interactive JS/CAPTCHA challenges (`cf-turnstile`, `g-recaptcha`), matching Retrofetch's existing block-detection behavior.

---

## 2. HTML Parsing (Replaces `selectolax`)

| Crate | Version (Published) | Edition / MSRV | License | CSS Selectors | Memory / Model | Recommendation |
| --- | --- | --- | --- | --- | --- | --- |
| **`scraper`** | `0.29.0` (2026-10-21) | 2024 / — | ISC | **Full CSS selector groups** (`selectors ^0.41.0`, `html5ever ^0.40.0`) | Full DOM tree (`ego-tree ^0.11.0`) | **Primary choice** |
| **`lol_html`** | `3.0.3` (2026-10-28) | 2024 / `1.85` | BSD-3-Clause | **Subset — NO comma `,` lists!** | Streaming, zero DOM tree | Only for huge streaming pages |
| **`tl`** | `0.7.8` (2024-01-29) | 2021 / — | MIT | Limited | Zero-copy DOM | **Avoid** (stalled since Jan 2024) |

- **URLs:** [crates.io/crates/scraper](https://crates.io/crates/scraper) · [docs.rs/scraper/0.29.0](https://docs.rs/scraper/0.29.0/scraper/struct.Selector.html) · [crates.io/crates/lol_html](https://crates.io/crates/lol_html) · [docs.rs/lol_html/3.0.3/Selector](https://docs.rs/lol_html/3.0.3/lol_html/struct.Selector.html)
- **Feature trap (`scraper 0.29.0`):** `default = ["main", "errors"]`, where `main` pulls in `getopts ^0.2.24` for the CLI binary! Use:
  ```toml
  scraper = { version = "0.29.0", default-features = false, features = ["errors"] }
  ```
- **Selector compatibility against Retrofetch's actual selectors** (`retrofetch/sources/`):
  - `h2.post-title a[href]`, `h2 a.post-title`, `.grid-posts > li.post-item`, `a.download-btn[hx-get]`, `.pages-nav .the-next-page a[href]` → supported by both `scraper` and `lol_html`.
  - **`.entry-content h4, .entry-content p`** (`romsim.py:174`) and **`.cf-turnstile, .g-recaptcha, input[type=password]`** (`_host_resolvers.py:391`) → **work directly in `scraper`** (`Selector::parse` accepts comma-separated selector groups), **FAIL in `lol_html 3.0.3`** (`lol_html::Selector` documents no `,` combinator — must split into separate element handlers with manual ordering/state).
  - `parent.css_first("span")` (`minerva_http.py:226`) and subtree traversal (`content.css(...)`) require a DOM tree; `scraper` maps 1:1 to `selectolax.lexbor`.

---

## 3. Archive Extraction (Replaces `zipfile`, `py7zr`, `rarfile`)

### 3.1 `zip` — `9.10.0`
- **URLs:** [crates.io/crates/zip](https://crates.io/crates/zip) · [docs.rs/zip/9.10.0](https://docs.rs/zip/9.10.0/zip/read/struct.ZipFile.html) · [github.com/zip-rs/zip2](https://github.com/zip-rs/zip2)
- **Published:** 2026-12-18 · **MSRV:** `1.89` · **Edition:** `2024` · **License:** MIT
- **Default features:** `aes-crypto`, `bzip2`, `deflate64`, `deflate` (`deflate-zopfli` + `deflate-flate2-zlib-rs`), `lzma`, `ppmd`, `time`, `zstd`, `xz`.
  - **Build trap:** `zstd` pulls C `libzstd` by default; opt into pure-Rust with `default-features = false` + `zstd-rs` (alongside `deflate-flate2-zlib-rs`, `deflate64`, `lzma`, `xz`, `ppmd`, `aes-crypto`, `bzip2` as needed).
  - **Ecosystem alignment:** `zip 9.10.0` already uses `sha1 ^0.11`, `hmac ^0.13`, `pbkdf2 ^0.13`, `aes ^0.9`, `lzma-rust2 ^0.26.0`, `zstd ^0.14.4` (aligned on RustCrypto `digest` 0.11!).
- **Async trap:** `zip` is strictly synchronous (`Read + Seek`). Always run inside `tokio::task::spawn_blocking`.
- **CRC32 inspection without extraction:** `archive.by_index_raw(i)?.crc32()` reads the central directory/header CRC32 without decompressing the entry (also `.size()`, `.compressed_size()`, `.compression()`, `.encrypted()`, `.is_dir()`, `.is_symlink()`, `.is_file()`). Note `read()` does not guarantee filling the buffer in a single call — use `read_exact()` or `std::io::copy`.
- **Path traversal safety:** Never use `.name()` directly. Use `.enclosed_name() -> Option<PathBuf>` (rejects NULL bytes, absolute paths, and escapes above root). Also reject entries where `.is_symlink()` is true.

### 3.2 `sevenz-rust2` — `0.29.0`
- **URLs:** [crates.io/crates/sevenz-rust2](https://crates.io/crates/sevenz-rust2) · [docs.rs/sevenz-rust2/0.29.0](https://docs.rs/sevenz-rust2/0.29.0/sevenz_rust2/) · [github.com/hasenbanck/sevenz-rust2](https://github.com/hasenbanck/sevenz-rust2)
- **Published:** 2026-12-20 · **MSRV:** `1.93` · **Edition:** `2024` · **License:** Apache-2.0
- **Features:** `default = ["aes256", "bzip2", "compress", "ppmd", "util"]`. Optional: `deflate` (`flate2` with `zlib-rs`), `lz4` (`lz4_flex ^0.14`), `brotli`, `zstd` (`^0.14`), `nt-time`.
  - Decompression-only slim config: `default-features = false, features = ["util", "aes256", "bzip2", "ppmd", "deflate"]` (skips `lzma-rust2/encoder` from `compress`).
  - Ecosystem alignment: uses `crc32fast ^1`, `lzma-rust2 ^0.26`, `aes ^0.9`, `cbc ^0.2`, `sha2 ^0.11` (`digest` 0.11!).
- **Entry listing:** Use `ArchiveReader::open(...)` / `for_each_entries(|entry, reader| ...)` (return `Ok(false)` to skip remaining entries in the current block). Note: solid 7z archives must decompress preceding entries in the same solid block.
- **CRITICAL Security Trap — Zip-Slip ([RUSTSEC-2026-0245](https://osv.dev/vulnerability/RUSTSEC-2026-0245) / [GHSA-qh76-45cr-8xrc](https://github.com/hasenbanck/sevenz-rust2/security/advisories/GHSA-qh76-45cr-8xrc) / CVE-2026-61725):**
  - Versions `<= 0.21.0` joined `dest.join(entry.name())` with no traversal guard (fixed in `>= 0.21.1`).
  - `default_entry_extract_fn` **still warns** that because it receives an already-joined path, it only rejects `..` components as a last line of defense. Always resolve paths with **`sevenz_rust2::safe_join(&dest, entry.name())?`** (available under feature `util`, non-WASM) *before* extracting, and enforce symlink checks + zip-bomb caps manually (sum declared `entry.size()` and wrap `reader` with `std::io::Read::take(remaining_budget + 1)`).

### 3.3 RAR Extraction: `unrar` / `unrar-ng` vs External CLI
| Option | Version (Published) | Build Deps | License / Redistribution Risk |
| --- | --- | --- | --- |
| **`unrar`** (`unrar_sys`) | `0.5.8` (2025-02-19) | C++ compiler (`cc`), links `libc++`/`libstdc++`, `winapi ^0.3` on Windows | **Vendored C++ UnRAR under non-free UnRAR license** (forbids building RAR compressor; GPL-incompatible; rejected by Fedora & Debian `main` — lives in `non-free`) |
| **`unrar-ng`** (`unrar_ng_sys`) | `0.7.7` (2026-05-07) | Same C++ toolchain (fork of `unrar`, MSRV `1.85`, Ed. 2024) | Same non-free UnRAR license taint |
| **External CLI (`unrar`/`unar`/`bsdtar`/`7z`)** | OS-provided | None (pure Rust binary) | **Clean MIT license**; matches Python `rarfile` behavior |

- **URLs:** [crates.io/crates/unrar](https://crates.io/crates/unrar) · [crates.io/crates/unrar-ng](https://crates.io/crates/unrar-ng) · [SPDX UnRAR](https://spdx.org/licenses/UnRAR.html) · [Fedora Licensing:Unrar](https://fedoraproject.org/wiki/Licensing:Unrar)
- **Other `unrar` limitations:** Sequential cursor-only API (no random access), no `fs::File`/byte-stream input (path only), cannot create archives.
- **Recommendation:** Shell out to external `unrar`/`unar`/`bsdtar`/`7z` via `tokio::process::Command` with `--` argument termination, explicit safe extraction flags, and post-extract path/symlink/size validation — identical architecture to Python's `rarfile` with zero C++ toolchain or non-free license risk.

---

## 4. Comment-Preserving YAML + Typed Config (Replaces `ruamel.yaml` + `pydantic`)

| Crate | Version (Published) | Status / Role |
| --- | --- | --- |
| **`serde_yaml_ng`** | `0.10.0` (2024-05-26) | Stagnant since May 2024; drops comments. **Avoid.** |
| **`serde_yml`** | `0.0.13` (2026-05-27) | **DEPRECATED** thin shim forwarding to `noyalib` (`0.0.65`, 2026-12-08). **Avoid.** |
| **`saphyr`** | `0.4.1` (2026-11-25) | Actively maintained low-level YAML 1.2 parser (no serde). |
| **`serde-saphyr`** | `3.1.0` (2026-12-13) | **Recommended for typed read/validation.** MSRV `1.89`, Ed. 2024, 26.6M recent downloads. Optional `validator`/`garde` integration. |
| **`yaml-edit`** | `0.3.6` (2026-10-31) | **Recommended for lossless comment-preserving writes.** Built on `rowan` CST. MSRV `1.70`, Ed. 2021, Apache-2.0. |

- **URLs:** [crates.io/crates/serde-saphyr](https://crates.io/crates/serde-saphyr) · [docs.rs/serde-saphyr/3.1.0](https://docs.rs/serde-saphyr/3.1.0/serde_saphyr/) · [crates.io/crates/yaml-edit](https://crates.io/crates/yaml-edit) · [docs.rs/yaml-edit/0.3.6](https://docs.rs/yaml-edit/0.3.6/yaml_edit/)
- **CRITICAL Trap — `serde-saphyr`'s `comments` feature is NOT `ruamel.yaml` round-trip editing:**
  `serde-saphyr`'s `Commented<T>` wrapper only captures/emits inline scalar comments (`value # comment`); it does **not** preserve arbitrary header comments, blank lines, quote styles, or key ordering across full struct deserialization/serialization.
- **Verified `yaml-edit 0.3.6` API** ([`struct.Mapping.html`](https://docs.rs/yaml-edit/0.3.6/yaml_edit/struct.Mapping.html), [`struct.Sequence.html`](https://docs.rs/yaml-edit/0.3.6/yaml_edit/struct.Sequence.html)):
  - Entry points: `Document::from_str(&str)`, `Document::from_file(&path)`, `YamlFile::from_str(&str)` (multi-doc).
  - Interior mutability via `rowan`: mutations take `&self` and apply directly to the shared CST (no need to re-insert modified sub-trees).
  - `Mapping`: `get`, `get_mapping`, `modify_mapping(key, |m| ...)`, `get_sequence`, `set(key, val)`, `set_with_field_order`, `remove(key)`, `rename_key(old, new)`, `insert_after`, `insert_before`, `insert_at_index_preserving`, `clear`.
  - `Sequence`: `get(idx)`, `push(val)`, `insert(idx, val)`, `set(idx, val)`, `remove(idx)`, `pop()`, `clear`.
  - Path helpers: `doc.try_get_path("server.host")`, `doc.try_set_path("database.host", "...")`, `doc.try_get_path("servers[0].host")`.
  - **Whitespace / line-ending trap:** `yaml-edit` handles CRLF and LF during lexing, and preserves original formatting, **but `Mapping::remove()` can leave trailing whitespace on lines or drop the final newline**. Normalize trailing spaces and ensure a single trailing `\n` when persisting to match Retrofetch's LF contract (`retrofetch/config.py:10`).
- **Recommended architecture:** Load and validate typed config structs with **`serde-saphyr 3.1.0`** (+ `serde 1.0.230`); mutate user config files on disk in-place with **`yaml-edit 0.3.6`**, then atomically write (temp file + rename).

---

## 5. XML/DAT, Hashing, CLI, Concurrency, and File Locking

| Crate | Exact Version (Published) | MSRV / Ed. | Default Features | Recommended Features / Notes |
| --- | --- | --- | --- | --- |
| **`quick-xml`** | `0.43.0` (2026-12-20) | `1.86` / 2024 | `[]` | Streaming reader/writer for No-Intro/Redump DATs; optional `encoding`, `serialize`, `serde-types`, `async-tokio`. |
| **`crc32fast`** | `1.5.6` (2026-11-24) | `1.63` / 2021 | `["std"]` | SIMD-accelerated IEEE CRC32 (matches `zlib.crc32`). |
| **`sha1`** | `0.11.0` (2026-03-27) | `1.85` / 2024 | `["alloc", "oid"]` | **Note:** `0.10.7` backport was published 2026-07-10, but `0.11.0` is `max_stable_version` and matches `zip 9.10` / `sevenz-rust2 0.29`. |
| **`md-5`** | `0.11.0` (2026-03-27) | `1.85` / 2024 | `["alloc", "oid"]` | Same `digest 0.11` generation as `sha1 0.11`. |
| **`digest`** | `0.11.3` (2026-05-03) | `1.85` / 2024 | `["block-api"]` | Shared trait crate — keep entire RustCrypto stack on `0.11`. |
| **`hex`** | `0.4.3` (2021-03-03) | — / 2018 | `["std"]` | **Required for lowercase hex formatting** with `digest 0.11` (see trap below). |
| **`serde`** | `1.0.230` (2026-12-08) | `1.71` / 2021 | `["std"]` | Add `derive`. |
| **`clap`** | `4.6.10` (2026-11-24) | `1.85` / 2024 | `["std", "color", "help", "usage", "error-context", "suggestions"]` | Add `derive` (+ optional `wrap_help`, `env`). |
| **`indicatif`** | `0.18.6` (2026-07-01) | `1.85` / 2021 | `["unicode-width", "wasmbind"]` | For non-WASM CLI, use `default-features = false, features = ["unicode-width"]` (skips `web-time`). |
| **`comfy-table`** | `8.0.1` (2026-09-25) | `1.88` / 2024 | `["tty"]` | `tty` pulls `crossterm`; add `custom_styling` if styled cells are needed. |
| **`tokio`** | `1.55.0` (2026-12-20) | `1.85` / 2021 | `[]` | Enable explicit set: `["rt-multi-thread", "macros", "fs", "io-util", "net", "time", "sync", "process", "signal"]`. |
| **`tokio-util`** | `0.7.20` (2026-10-09) | `1.85` / 2021 | `[]` | `io` / `codec` as needed for streaming. |
| **`futures-util`** | `0.3.34` (2026-08-11) | `1.71` / 2018 | `["std", "async-await", "async-await-macro"]` | `StreamExt` for HTTP byte streams. |
| **`rayon`** | `1.12.0` (2026-04-14) | `1.80` / 2021 | `[]` | Parallel DAT indexing / local library hashing. |
| **`fs2`** | `0.4.3` (**2018-01-06**) | — | — | **Unmaintained — do NOT use.** Use `std::fs::File::lock` (Rust 1.89+). |
| **`fs4`** *(fallback only)* | `1.1.1` (2026-12-02) | `1.75` / 2021 | `["sync"]` | Pure-Rust (`rustix`) successor to `fs2`; only needed if async file locking (`tokio` feature) is required. |

- **CRITICAL Trap — `digest 0.11` (`sha1 0.11` / `md-5 0.11`) removed `LowerHex`:**
  In `0.10`, `format!("{:x}", hasher.finalize())` compiled. In `0.11`, `finalize()` returns `Array<u8, N>` which **does NOT implement `LowerHex`** ([RustCrypto/hashes#848](https://github.com/RustCrypto/hashes/issues/848)). Use `hex::encode(hasher.finalize())` instead. Also note `sha1 0.11` has **no `std` or `asm` feature** flags (`default = ["alloc", "oid"]`). All RustCrypto crates sharing `digest` (`sha1`, `md-5`, `sha2`, `hmac`, `aes`, `pbkdf2`) must stay on the `0.11` / `0.9` / `0.13` lockstep generation — `zip 9.10.0` and `sevenz-rust2 0.29.0` already do.
- **File locking in Rust 1.89+ (`std::fs::File::lock`):**
  Stabilized in **Rust 1.89.0 (2025-08-07)** ([blog.rust-lang.org](https://blog.rust-lang.org/2025/08/07/Rust-1.89.0/), [`std::fs::File`](https://doc.rust-lang.org/1.89.0/std/fs/struct.File.html)):
  - `File::lock(&self) -> io::Result<()>` (exclusive, blocking)
  - `File::lock_shared(&self) -> io::Result<()>` (shared, blocking)
  - `File::try_lock(&self) -> Result<(), TryLockError>` (`TryLockError::{WouldBlock, Error(io::Error)}`)
  - `File::try_lock_shared(&self) -> Result<(), TryLockError>`
  - `File::unlock(&self) -> io::Result<()>` (also unlocked automatically on `Drop`)
  - **Cross-platform trap:** Unix locks (`flock`) are advisory (only coordinate cooperating processes); Windows uses `LockFileEx`, where locking semantics differ from POSIX for non-lockholders and certain shared-lock edge cases ([rust-lang/rust#157045](https://github.com/rust-lang/rust/issues/157045)). Always open a dedicated lockfile (e.g., `.lock`) rather than locking the target file you atomically replace with `rename()`.

---

## Suggested `Cargo.toml` Baseline

```toml
[package]
edition = "2024"
rust-version = "1.98" # or 1.93 if `wreq` is optional and not built by default

[features]
default = []
impersonate = ["dep:wreq", "dep:wreq-util"] # requires BoringSSL build tools (cmake/perl/llvm + nasm on Windows)

[dependencies]
# HTTP & TLS
reqwest = { version = "0.13.5", default-features = false, features = [
    "rustls-no-provider",
    "http2",
    "stream",
    "cookies",
    "gzip",
    "brotli",
    "deflate",
    "charset",
    "system-proxy",
] }
rustls = { version = "0.23.49", default-features = false, features = ["ring", "std", "tls12", "logging"] }
wreq = { version = "0.16.5", optional = true, features = ["cookies", "stream", "gzip", "brotli", "deflate", "zstd", "system-proxy"] }
wreq-util = { version = "0.2.1", optional = true }

# HTML
scraper = { version = "0.29.0", default-features = false, features = ["errors"] }

# Archives (RAR via external CLI — avoids C++ / non-free UnRAR license)
zip = { version = "9.10.0", default-features = false, features = [
    "aes-crypto",
    "bzip2",
    "deflate64",
    "deflate-flate2-zlib-rs",
    "lzma",
    "ppmd",
    "time",
    "xz",
    "zstd-rs",
] }
sevenz-rust2 = { version = "0.29.0", default-features = false, features = ["util", "aes256", "bzip2", "ppmd", "deflate"] }

# Config & Serialization
serde = { version = "1.0.230", features = ["derive"] }
serde-saphyr = "3.1.0"
yaml-edit = "0.3.6"
quick-xml = "0.43.0"

# Hashing
crc32fast = "1.5.6"
sha1 = "0.11.0"
md-5 = "0.11.0"
hex = "0.4.3"

# CLI & UI
clap = { version = "4.6.10", features = ["derive"] }
indicatif = { version = "0.18.6", default-features = false, features = ["unicode-width"] }
comfy-table = "8.0.1"

# Async & Parallel
tokio = { version = "1.55.0", features = ["rt-multi-thread", "macros", "fs", "io-util", "net", "time", "sync", "process", "signal"] }
tokio-util = { version = "0.7.20", features = ["io"] }
futures-util = "0.3.34"
rayon = "1.12.0"

[target.'cfg(any(target_os = "linux", target_os = "android"))'.dependencies]
wreq = { version = "0.16.5", optional = true, features = ["prefix-symbols"] }
```

---

## Primary Sources
- Crates.io JSON API endpoints queried on 2026-12-21 for: `reqwest`, `wreq`, `wreq-util`, `btls`, `btls-sys`, `rquest`, `rustls`, `ring`, `cyper`, `nyquest`, `impit`, `scraper`, `tl`, `lol_html`, `zip`, `sevenz-rust2`, `unrar`, `unrar_sys`, `unrar-ng`, `serde_yaml_ng`, `serde_yml`, `saphyr`, `serde-saphyr`, `noyalib`, `yaml-edit`, `quick-xml`, `crc32fast`, `sha1`, `md-5`, `digest`, `hex`, `serde`, `clap`, `indicatif`, `comfy-table`, `tokio`, `tokio-util`, `futures-util`, `rayon`, `fs2`, `fs4`.
- Docs.rs rustdoc JSON: `wreq 0.16.5` (`Client`, `ClientBuilder`, `RequestBuilder`, `Response`, `redirect::Policy`), `wreq-util 0.2.1` (`Emulation`, `Profile`, `Platform`), `lol_html 3.0.3` (`Selector`), `scraper 0.29.0` (`Selector`), `yaml-edit 0.3.6` (`Mapping`, `Sequence`), `zip 9.10.0` (`ZipFile`).
- Upstream CI & security advisories:
  - [`0x676e67/wreq/.github/compilation-guide/build.yml`](https://raw.githubusercontent.com/0x676e67/wreq/main/.github/compilation-guide/build.yml)
  - [`0x676e67/wreq/Cargo.toml`](https://raw.githubusercontent.com/0x676e67/wreq/main/Cargo.toml)
  - [BoringSSL `BUILDING.md`](https://boringssl.googlesource.com/boringssl/+/main/BUILDING.md)
  - [reqwest v0.13.0 release](https://github.com/seanmonstar/reqwest/releases/tag/v0.13.0), [reqwest#2924](https://github.com/seanmonstar/reqwest/issues/2924), [reqwest#2937](https://github.com/seanmonstar/reqwest/issues/2937)
  - [RUSTSEC-2026-0245](https://osv.dev/vulnerability/RUSTSEC-2026-0245) / [GHSA-qh76-45cr-8xrc](https://github.com/hasenbanck/sevenz-rust2/security/advisories/GHSA-qh76-45cr-8xrc)
  - [RustCrypto/hashes#848](https://github.com/RustCrypto/hashes/issues/848)
  - [Announcing Rust 1.89.0](https://blog.rust-lang.org/2025/08/07/Rust-1.89.0/) & [rust-lang/rust#157045](https://github.com/rust-lang/rust/issues/157045)
  - [SPDX UnRAR License](https://spdx.org/licenses/UnRAR.html) & [Fedora Licensing:Unrar](https://fedoraproject.org/wiki/Licensing:Unrar)