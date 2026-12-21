//! DAT parser (Logiqx / ClrMamePro XML) and hash verifier.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use crc32fast::Hasher as Crc32Hasher;
use digest::Digest;
use md5::Md5;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader as XmlReader, XmlVersion};
use rayon::prelude::*;
use sha1::Sha1;
use zip::ZipArchive;

use crate::catalog::strip_disc_marker;

const DAT_INDEX_CACHE_MAX: usize = 32;
const HASH_BUFFER_SIZE: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum DatError {
    #[error("I/O error reading DAT: {0}")]
    Io(#[from] io::Error),
    #[error("XML parse error in DAT: {0}")]
    Xml(String),
    #[error("stream exceeded max_bytes ({0})")]
    StreamLimitExceeded(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RomEntry {
    pub name: String,
    pub size: u64,
    pub crc32: Option<String>,
    pub md5: Option<String>,
    pub sha1: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatGameEntry {
    pub name: String,
    pub description: String,
    pub category: Option<String>,
    pub roms: Vec<RomEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DatEntry {
    pub games: Vec<DatGameEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileHashes {
    pub sha1: String,
    pub md5: String,
    pub crc32: String,
}

impl FileHashes {
    pub fn matches_requirements(&self, expected: &RomEntry) -> bool {
        (expected.sha1.is_none() || !self.sha1.is_empty())
            && (expected.md5.is_none() || !self.md5.is_empty())
            && (expected.crc32.is_none() || !self.crc32.is_empty())
    }

    pub fn is_empty(&self) -> bool {
        self.sha1.is_empty() && self.md5.is_empty() && self.crc32.is_empty()
    }
}

pub struct StreamHasher {
    sha1: Option<Sha1>,
    md5: Option<Md5>,
    crc32: Option<Crc32Hasher>,
    bytes_read: u64,
    max_bytes: Option<u64>,
}

impl StreamHasher {
    pub fn new(need_sha1: bool, need_md5: bool, need_crc32: bool, max_bytes: Option<u64>) -> Self {
        Self {
            sha1: need_sha1.then(Sha1::new),
            md5: need_md5.then(Md5::new),
            crc32: need_crc32.then(Crc32Hasher::new),
            bytes_read: 0,
            max_bytes,
        }
    }

    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    pub fn update(&mut self, chunk: &[u8]) -> Result<(), DatError> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.bytes_read = self.bytes_read.saturating_add(chunk.len() as u64);
        if let Some(limit) = self.max_bytes
            && self.bytes_read > limit
        {
            return Err(DatError::StreamLimitExceeded(limit));
        }
        if let Some(h) = &mut self.sha1 {
            h.update(chunk);
        }
        if let Some(h) = &mut self.md5 {
            h.update(chunk);
        }
        if let Some(h) = &mut self.crc32 {
            h.update(chunk);
        }
        Ok(())
    }

    pub fn finish(self) -> FileHashes {
        let sha1 = self
            .sha1
            .map(|h| hex::encode(h.finalize()))
            .unwrap_or_default();
        let md5 = self
            .md5
            .map(|h| hex::encode(h.finalize()))
            .unwrap_or_default();
        let crc32 = self
            .crc32
            .map(|h| format!("{:08x}", h.finalize()))
            .unwrap_or_default();
        FileHashes { sha1, md5, crc32 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    pub matched: bool,
    pub reason: Option<String>,
    pub computed_sha1: String,
    pub computed_crc32: String,
    pub computed_md5: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipVerifyStatus {
    Verified,
    Failed,
    Unverified,
}

impl ZipVerifyStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Failed => "failed",
            Self::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DatIndex {
    pub dat: DatEntry,
    pub games_by_base_title: HashMap<String, DatGameEntry>,
    pub roms_by_name: HashMap<String, RomEntry>,
    pub roms_by_stem: HashMap<String, RomEntry>,
}

impl DatIndex {
    pub fn find_rom(&self, filename: &str) -> Option<&RomEntry> {
        if let Some(rom) = self.roms_by_name.get(filename) {
            return Some(rom);
        }
        let stem = Path::new(filename).file_stem().and_then(|s| s.to_str())?;
        self.roms_by_stem.get(stem)
    }
}

type CacheKey = (PathBuf, i128, u64);

struct DatCache {
    entries: HashMap<CacheKey, Arc<DatIndex>>,
    order: VecDeque<CacheKey>,
}

impl DatCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Arc<DatIndex>> {
        let hit = self.entries.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(hit)
    }

    fn insert(&mut self, resolved: &Path, key: CacheKey, value: Arc<DatIndex>) {
        let stale: Vec<CacheKey> = self
            .entries
            .keys()
            .filter(|(p, _, _)| p == resolved)
            .cloned()
            .collect();
        for old in stale {
            self.entries.remove(&old);
            if let Some(pos) = self.order.iter().position(|k| k == &old) {
                self.order.remove(pos);
            }
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key);
        while self.entries.len() > DAT_INDEX_CACHE_MAX {
            if let Some(evict) = self.order.pop_front() {
                self.entries.remove(&evict);
            } else {
                break;
            }
        }
    }
}

static DAT_INDEX_CACHE: LazyLock<Mutex<DatCache>> = LazyLock::new(|| Mutex::new(DatCache::new()));

fn parse_rom_attrs(e: &BytesStart<'_>) -> RomEntry {
    let mut name = String::new();
    let mut size: u64 = 0;
    let mut crc32: Option<String> = None;
    let mut md5: Option<String> = None;
    let mut sha1: Option<String> = None;

    for attr in e.attributes().with_checks(false).flatten() {
        let key = attr.key.as_ref();
        let Ok(val) = attr.normalized_value(XmlVersion::Implicit1_0) else {
            continue;
        };
        match key {
            "name" => name = val.into_owned(),
            "size" => size = val.trim().parse::<u64>().unwrap_or(0),
            "crc" if !val.is_empty() => crc32 = Some(val.to_ascii_lowercase()),
            "md5" if !val.is_empty() => md5 = Some(val.to_ascii_lowercase()),
            "sha1" if !val.is_empty() => sha1 = Some(val.to_ascii_lowercase()),
            _ => {}
        }
    }

    RomEntry {
        name,
        size,
        crc32,
        md5,
        sha1,
    }
}

fn parse_game_attrs(e: &BytesStart<'_>) -> (String, Option<String>) {
    let mut name = String::new();
    let mut category: Option<String> = None;
    for attr in e.attributes().with_checks(false).flatten() {
        let key = attr.key.as_ref();
        let Ok(val) = attr.normalized_value(XmlVersion::Implicit1_0) else {
            continue;
        };
        match key {
            "name" => name = val.into_owned(),
            "category" if !val.is_empty() => category = Some(val.into_owned()),
            _ => {}
        }
    }
    (name, category)
}

fn is_game_tag(tag: &str) -> bool {
    tag == "game" || tag == "machine"
}

/// Streaming Logiqx / ClrMamePro XML DAT parser.
pub fn parse_dat_from_reader<R: BufRead>(reader: R) -> Result<DatEntry, DatError> {
    let mut xml = XmlReader::from_reader(reader);
    xml.config_mut().trim_text(false);

    let mut buf = Vec::with_capacity(4096);
    let mut games: Vec<DatGameEntry> = Vec::new();
    let mut current_game: Option<DatGameEntry> = None;
    let mut in_description = false;
    let mut in_category = false;
    let mut text_buf = String::new();

    loop {
        buf.clear();
        match xml.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = e.name();
                let local = tag.as_ref();
                if is_game_tag(local) {
                    let (name, category) = parse_game_attrs(&e);
                    current_game = Some(DatGameEntry {
                        name,
                        description: String::new(),
                        category,
                        roms: Vec::new(),
                    });
                } else if let Some(game) = &mut current_game {
                    if local == "rom" {
                        game.roms.push(parse_rom_attrs(&e));
                    } else if local == "description" {
                        in_description = true;
                        text_buf.clear();
                    } else if local == "category" {
                        in_category = true;
                        text_buf.clear();
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = e.name();
                let local = tag.as_ref();
                if is_game_tag(local) {
                    let (name, category) = parse_game_attrs(&e);
                    games.push(DatGameEntry {
                        description: name.clone(),
                        name,
                        category,
                        roms: Vec::new(),
                    });
                } else if local == "rom"
                    && let Some(game) = &mut current_game
                {
                    game.roms.push(parse_rom_attrs(&e));
                }
            }
            Ok(Event::Text(e)) => {
                if in_description || in_category {
                    text_buf.push_str(&e.xml10_content());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_description || in_category {
                    if let Ok(Some(ch)) = e.resolve_char_ref() {
                        text_buf.push(ch);
                    } else {
                        let entity = e.xml10_content();
                        if let Some(resolved) = resolve_xml_entity(&entity) {
                            text_buf.push_str(resolved);
                        } else {
                            text_buf.push('&');
                            text_buf.push_str(&entity);
                            text_buf.push(';');
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_description || in_category {
                    text_buf.push_str(&e.xml10_content());
                }
            }
            Ok(Event::End(e)) => {
                let tag = e.name();
                let local = tag.as_ref();
                if local == "description" && in_description {
                    in_description = false;
                    if let Some(game) = &mut current_game
                        && !text_buf.is_empty()
                    {
                        game.description = std::mem::take(&mut text_buf);
                    }
                    text_buf.clear();
                } else if local == "category" && in_category {
                    in_category = false;
                    if let Some(game) = &mut current_game
                        && !text_buf.is_empty()
                        && game.category.is_none()
                    {
                        game.category = Some(std::mem::take(&mut text_buf));
                    }
                    text_buf.clear();
                } else if is_game_tag(local)
                    && let Some(mut game) = current_game.take()
                {
                    if game.description.is_empty() {
                        game.description = game.name.clone();
                    }
                    games.push(game);
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(DatError::Xml(err.to_string())),
        }
    }

    Ok(DatEntry { games })
}

pub fn parse_dat(dat_path: &Path) -> Result<DatEntry, DatError> {
    let file = File::open(dat_path)?;
    parse_dat_from_reader(BufReader::with_capacity(64 * 1024, file))
}

pub fn build_dat_index(dat: DatEntry) -> DatIndex {
    let mut games_by_base_title: HashMap<String, DatGameEntry> = HashMap::new();
    let mut roms_by_name: HashMap<String, RomEntry> = HashMap::new();
    let mut roms_by_stem: HashMap<String, RomEntry> = HashMap::new();

    for game in &dat.games {
        let base_key = strip_disc_marker(&game.name).to_lowercase();
        games_by_base_title
            .entry(base_key)
            .or_insert_with(|| game.clone());
        for rom in &game.roms {
            roms_by_name.insert(rom.name.clone(), rom.clone());
            if let Some(stem) = Path::new(&rom.name).file_stem().and_then(|s| s.to_str()) {
                roms_by_stem
                    .entry(stem.to_string())
                    .or_insert_with(|| rom.clone());
            }
        }
    }

    DatIndex {
        dat,
        games_by_base_title,
        roms_by_name,
        roms_by_stem,
    }
}

pub fn load_dat_index_from_bytes(bytes: &[u8]) -> Result<DatIndex, DatError> {
    let dat = parse_dat_from_reader(Cursor::new(bytes))?;
    Ok(build_dat_index(dat))
}

fn cache_key_for_path(resolved: &Path) -> io::Result<CacheKey> {
    let meta = fs::metadata(resolved)?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    Ok((resolved.to_path_buf(), mtime_ns, meta.len()))
}

pub fn load_dat_index(dat_path: &Path) -> Result<Arc<DatIndex>, DatError> {
    let resolved = fs::canonicalize(dat_path)?;
    let key = cache_key_for_path(&resolved)?;
    if let Ok(mut cache) = DAT_INDEX_CACHE.lock()
        && let Some(hit) = cache.get(&key)
    {
        return Ok(hit);
    }

    let dat = parse_dat(&resolved)?;
    let index = Arc::new(build_dat_index(dat));
    let fresh_key = cache_key_for_path(&resolved).unwrap_or(key);
    if let Ok(mut cache) = DAT_INDEX_CACHE.lock() {
        cache.insert(&resolved, fresh_key, Arc::clone(&index));
    }
    Ok(index)
}

pub fn hash_stream<R: Read>(
    reader: &mut R,
    need_sha1: bool,
    need_md5: bool,
    need_crc32: bool,
) -> io::Result<FileHashes> {
    if !(need_sha1 || need_md5 || need_crc32) {
        return Ok(FileHashes::default());
    }
    let mut hasher = StreamHasher::new(need_sha1, need_md5, need_crc32, None);
    let mut buf = vec![0u8; HASH_BUFFER_SIZE];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let _ = hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

pub fn hash_file(
    file: &Path,
    need_sha1: bool,
    need_md5: bool,
    need_crc32: bool,
) -> io::Result<FileHashes> {
    if !(need_sha1 || need_md5 || need_crc32) {
        return Ok(FileHashes::default());
    }
    let mut f = File::open(file)?;
    hash_stream(&mut f, need_sha1, need_md5, need_crc32)
}

pub fn verify_hashes(
    size: u64,
    expected: &RomEntry,
    sha1: &str,
    md5: &str,
    crc32: &str,
) -> VerifyResult {
    if expected.size != 0 && size != expected.size {
        return VerifyResult {
            matched: false,
            reason: Some(format!(
                "size mismatch: expected {}, got {}",
                expected.size, size
            )),
            computed_sha1: String::new(),
            computed_crc32: String::new(),
            computed_md5: String::new(),
        };
    }
    if let Some(exp_sha1) = &expected.sha1
        && !sha1.eq_ignore_ascii_case(exp_sha1)
    {
        return VerifyResult {
            matched: false,
            reason: Some(format!("sha1 mismatch: expected {exp_sha1}, got {sha1}")),
            computed_sha1: sha1.to_string(),
            computed_crc32: crc32.to_string(),
            computed_md5: md5.to_string(),
        };
    }
    if let Some(exp_crc) = &expected.crc32
        && !crc32.eq_ignore_ascii_case(exp_crc)
    {
        return VerifyResult {
            matched: false,
            reason: Some(format!("crc32 mismatch: expected {exp_crc}, got {crc32}")),
            computed_sha1: sha1.to_string(),
            computed_crc32: crc32.to_string(),
            computed_md5: md5.to_string(),
        };
    }
    if let Some(exp_md5) = &expected.md5
        && !md5.eq_ignore_ascii_case(exp_md5)
    {
        return VerifyResult {
            matched: false,
            reason: Some(format!("md5 mismatch: expected {exp_md5}, got {md5}")),
            computed_sha1: sha1.to_string(),
            computed_crc32: crc32.to_string(),
            computed_md5: md5.to_string(),
        };
    }
    VerifyResult {
        matched: true,
        reason: None,
        computed_sha1: sha1.to_string(),
        computed_crc32: crc32.to_string(),
        computed_md5: md5.to_string(),
    }
}

pub fn verify_file(
    file: &Path,
    expected: &RomEntry,
    precomputed_hashes: Option<&FileHashes>,
) -> VerifyResult {
    let actual_size = match fs::metadata(file) {
        Ok(meta) => meta.len(),
        Err(_) => {
            return VerifyResult {
                matched: false,
                reason: Some(format!("file not found: {}", file.display())),
                computed_sha1: String::new(),
                computed_crc32: String::new(),
                computed_md5: String::new(),
            };
        }
    };
    if expected.size != 0 && actual_size != expected.size {
        return verify_hashes(actual_size, expected, "", "", "");
    }

    let computed;
    let hashes = match precomputed_hashes {
        Some(h) if h.matches_requirements(expected) => h,
        _ => match hash_file(
            file,
            expected.sha1.is_some(),
            expected.md5.is_some(),
            expected.crc32.is_some(),
        ) {
            Ok(h) => {
                computed = h;
                &computed
            }
            Err(err) => {
                return VerifyResult {
                    matched: false,
                    reason: Some(format!("failed to hash file: {err}")),
                    computed_sha1: String::new(),
                    computed_crc32: String::new(),
                    computed_md5: String::new(),
                };
            }
        },
    };

    verify_hashes(
        actual_size,
        expected,
        &hashes.sha1,
        &hashes.md5,
        &hashes.crc32,
    )
}

fn is_unsafe_zip_member_name(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') {
        return true;
    }
    let normalized = name.replace('\\', "/");
    if normalized.starts_with('/') {
        return true;
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    normalized.split('/').any(|part| part == "..")
}

fn basename_of_member(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

pub fn verify_zip_member(
    archive_path: &Path,
    expected: &RomEntry,
) -> (ZipVerifyStatus, Option<String>, Option<VerifyResult>) {
    let meta = match fs::symlink_metadata(archive_path) {
        Ok(m) => m,
        Err(_) => {
            return (
                ZipVerifyStatus::Unverified,
                Some("corrupt or unreadable zip archive".to_string()),
                None,
            );
        }
    };
    if !meta.file_type().is_file() {
        return (
            ZipVerifyStatus::Unverified,
            Some("archive is not a regular file".to_string()),
            None,
        );
    }

    let file = match File::open(archive_path) {
        Ok(f) => f,
        Err(_) => {
            return (
                ZipVerifyStatus::Unverified,
                Some("corrupt or unreadable zip archive".to_string()),
                None,
            );
        }
    };
    let mut archive = match ZipArchive::new(file) {
        Ok(a) => a,
        Err(_) => {
            return (
                ZipVerifyStatus::Unverified,
                Some("corrupt or unreadable zip archive".to_string()),
                None,
            );
        }
    };

    let mut candidates: Vec<(usize, String)> = Vec::new();
    for idx in 0..archive.len() {
        let Ok(raw) = archive.by_index_raw(idx) else {
            return (
                ZipVerifyStatus::Unverified,
                Some("corrupt or unreadable zip archive".to_string()),
                None,
            );
        };
        if raw.is_dir() {
            continue;
        }
        let Ok(name) = raw.name() else {
            return (
                ZipVerifyStatus::Unverified,
                Some("unsafe zip member".to_string()),
                None,
            );
        };
        candidates.push((idx, name.into_owned()));
    }

    let target_idx = if let Some((idx, _)) = candidates
        .iter()
        .find(|(_, name)| basename_of_member(name) == expected.name)
    {
        *idx
    } else if candidates.len() == 1 {
        candidates[0].0
    } else {
        return (
            ZipVerifyStatus::Unverified,
            Some("zip member not found".to_string()),
            None,
        );
    };

    // Inspect raw header first (also enables zero-decompression CRC32 fast path).
    let (member_size, header_crc32, is_unsafe) = match archive.by_index_raw(target_idx) {
        Ok(raw) => {
            let name_str = raw.name().ok().map(|c| c.into_owned()).unwrap_or_default();
            let symlink =
                raw.is_symlink() || raw.unix_mode().is_some_and(|m| (m & 0o170000) == 0o120000);
            let bad =
                symlink || raw.enclosed_name().is_none() || is_unsafe_zip_member_name(&name_str);
            (raw.size(), raw.crc32(), bad)
        }
        Err(_) => {
            return (
                ZipVerifyStatus::Unverified,
                Some("corrupt or unreadable zip archive".to_string()),
                None,
            );
        }
    };

    if is_unsafe {
        return (
            ZipVerifyStatus::Unverified,
            Some("unsafe zip member".to_string()),
            None,
        );
    }

    if expected.size != 0 && member_size != expected.size {
        let res = VerifyResult {
            matched: false,
            reason: Some(format!(
                "zip member size mismatch: expected {}, got {}",
                expected.size, member_size
            )),
            computed_sha1: String::new(),
            computed_crc32: String::new(),
            computed_md5: String::new(),
        };
        return (ZipVerifyStatus::Failed, res.reason.clone(), Some(res));
    }

    // Fast path: if only CRC32 (and/or size) is required, read header CRC32 via by_index_raw
    // without decompressing the entry.
    if expected.sha1.is_none() && expected.md5.is_none() {
        let crc_hex = if expected.crc32.is_some() {
            format!("{header_crc32:08x}")
        } else {
            String::new()
        };
        let res = verify_hashes(member_size, expected, "", "", &crc_hex);
        return if res.matched {
            (ZipVerifyStatus::Verified, None, Some(res))
        } else {
            let reason = res
                .reason
                .clone()
                .or_else(|| Some("hash mismatch".to_string()));
            (ZipVerifyStatus::Failed, reason, Some(res))
        };
    }

    let mut member = match archive.by_index(target_idx) {
        Ok(m) => m,
        Err(_) => {
            return (
                ZipVerifyStatus::Unverified,
                Some("corrupt or unreadable zip archive".to_string()),
                None,
            );
        }
    };

    let mut hasher = StreamHasher::new(
        expected.sha1.is_some(),
        expected.md5.is_some(),
        expected.crc32.is_some(),
        (expected.size > 0).then_some(expected.size),
    );
    let mut buf = vec![0u8; HASH_BUFFER_SIZE];
    loop {
        match member.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if hasher.update(&buf[..n]).is_err() {
                    let res = VerifyResult {
                        matched: false,
                        reason: Some(format!(
                            "zip member size mismatch: expected {}, got >{}",
                            expected.size, expected.size
                        )),
                        computed_sha1: String::new(),
                        computed_crc32: String::new(),
                        computed_md5: String::new(),
                    };
                    return (ZipVerifyStatus::Failed, res.reason.clone(), Some(res));
                }
            }
            Err(_) => {
                return (
                    ZipVerifyStatus::Unverified,
                    Some("corrupt or unreadable zip archive".to_string()),
                    None,
                );
            }
        }
    }

    let bytes_read = hasher.bytes_read();
    let hashes = hasher.finish();
    let res = verify_hashes(
        bytes_read,
        expected,
        &hashes.sha1,
        &hashes.md5,
        &hashes.crc32,
    );
    if res.matched {
        (ZipVerifyStatus::Verified, None, Some(res))
    } else {
        let reason = res
            .reason
            .clone()
            .or_else(|| Some("hash mismatch".to_string()));
        (ZipVerifyStatus::Failed, reason, Some(res))
    }
}

/// Verify all regular non-symlink files in `dir` against `index` in parallel using `rayon`.
pub fn verify_directory_parallel(dir: &Path, index: &DatIndex) -> Vec<(PathBuf, VerifyResult)> {
    let mut files: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                fs::symlink_metadata(p)
                    .map(|m| m.file_type().is_file())
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => return Vec::new(),
    };
    files.sort();

    files
        .into_par_iter()
        .map(|path| {
            let filename = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let is_zip = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"));

            let result = if let Some(expected) = index.roms_by_name.get(filename) {
                verify_file(&path, expected, None)
            } else if is_zip {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if let Some(expected) = index.roms_by_stem.get(stem) {
                    match verify_zip_member(&path, expected) {
                        (_, _, Some(res)) => res,
                        (_, reason, None) => VerifyResult {
                            matched: false,
                            reason,
                            computed_sha1: String::new(),
                            computed_crc32: String::new(),
                            computed_md5: String::new(),
                        },
                    }
                } else {
                    VerifyResult {
                        matched: false,
                        reason: Some(format!("no DAT entry for {filename}")),
                        computed_sha1: String::new(),
                        computed_crc32: String::new(),
                        computed_md5: String::new(),
                    }
                }
            } else if let Some(expected) = index.find_rom(filename) {
                verify_file(&path, expected, None)
            } else {
                VerifyResult {
                    matched: false,
                    reason: Some(format!("no DAT entry for {filename}")),
                    computed_sha1: String::new(),
                    computed_crc32: String::new(),
                    computed_md5: String::new(),
                }
            };
            (path, result)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    const SAMPLE_DAT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<datafile>
  <game name="Super Game &amp; Watch (USA)">
    <description>Super Game &amp; Watch (USA)</description>
    <rom name="Super Game &amp; Watch (USA).sfc" size="5" crc="3610a686" md5="5d41402abc4b2a76b9719d911017c592" sha1="aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d"/>
  </game>
  <machine name="Disc Game (USA) (Disc 1)">
    <description>Disc Game (USA) (Disc 1)</description>
    <rom name="Disc Game (USA) (Disc 1).bin" size="4" crc="d87f7e0c"/>
  </machine>
</datafile>
"#;

    #[test]
    fn parses_logiqx_and_clrmamepro_bytes() {
        let index = load_dat_index_from_bytes(SAMPLE_DAT.as_bytes()).unwrap();
        assert_eq!(index.dat.games.len(), 2);
        let rom = index
            .roms_by_name
            .get("Super Game & Watch (USA).sfc")
            .unwrap();
        assert_eq!(rom.size, 5);
        assert_eq!(rom.crc32.as_deref(), Some("3610a686"));
        assert_eq!(
            rom.sha1.as_deref(),
            Some("aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d")
        );
        assert!(index.games_by_base_title.contains_key("disc game (usa)"));
    }

    #[test]
    fn verify_file_exact_match_and_mismatch() {
        let tmp = TempDir::new().unwrap();
        let index = load_dat_index_from_bytes(SAMPLE_DAT.as_bytes()).unwrap();
        let rom = index
            .roms_by_name
            .get("Super Game & Watch (USA).sfc")
            .unwrap();

        let good = tmp.path().join("Super Game & Watch (USA).sfc");
        fs::write(&good, b"hello").unwrap();
        let ok = verify_file(&good, rom, None);
        assert!(ok.matched);
        assert!(ok.reason.is_none());
        assert_eq!(ok.computed_sha1, "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");
        assert_eq!(ok.computed_crc32, "3610a686");

        let bad_hash = tmp.path().join("bad.sfc");
        fs::write(&bad_hash, b"world").unwrap();
        let fail = verify_file(&bad_hash, rom, None);
        assert!(!fail.matched);
        assert!(fail.reason.as_deref().unwrap().contains("sha1 mismatch"));

        let bad_size = tmp.path().join("short.sfc");
        fs::write(&bad_size, b"hi").unwrap();
        let fail_size = verify_file(&bad_size, rom, None);
        assert!(!fail_size.matched);
        assert!(
            fail_size
                .reason
                .as_deref()
                .unwrap()
                .contains("size mismatch")
        );
    }

    #[test]
    fn verify_zip_member_streaming_and_crc_fast_path() {
        let tmp = TempDir::new().unwrap();
        let index = load_dat_index_from_bytes(SAMPLE_DAT.as_bytes()).unwrap();
        let rom_full = index
            .roms_by_name
            .get("Super Game & Watch (USA).sfc")
            .unwrap();
        let rom_crc_only = index
            .roms_by_name
            .get("Disc Game (USA) (Disc 1).bin")
            .unwrap();

        let zip_path = tmp.path().join("Super Game & Watch (USA).zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("Super Game & Watch (USA).sfc", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"hello").unwrap();
            zw.finish().unwrap();
        }
        let (status, reason, res) = verify_zip_member(&zip_path, rom_full);
        assert_eq!(status, ZipVerifyStatus::Verified);
        assert!(reason.is_none());
        assert!(res.unwrap().matched);

        let zip_crc = tmp.path().join("disc.zip");
        {
            let f = File::create(&zip_crc).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file("Disc Game (USA) (Disc 1).bin", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"test").unwrap();
            zw.finish().unwrap();
        }
        let (status, _, res) = verify_zip_member(&zip_crc, rom_crc_only);
        assert_eq!(status, ZipVerifyStatus::Verified);
        assert!(res.unwrap().matched);

        let results = verify_directory_parallel(tmp.path(), &index);
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|(p, r)| p == &zip_path && r.matched));
    }
}
