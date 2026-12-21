//! Strict, bounded bencode decoder and torrent metadata/infohash extractor.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use sha1::{Digest, Sha1};
use thiserror::Error;

pub const MAX_TORRENT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TORRENT_FILES: usize = 50_000;
pub const MAX_PATH_DEPTH: usize = 32;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_COLLECTION_BYTES: u64 = 100 * 1024 * 1024 * 1024 * 1024; // 100 TiB
pub const MAX_BENCODE_DEPTH: usize = 64;
pub const MAX_BENCODE_ITEMS: usize = 100_000;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "aux", "clock$", "con", "conin$", "conout$", "nul", "prn", "com1", "com2", "com3", "com4",
    "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7",
    "lpt8", "lpt9",
];

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BencodeError {
    #[error("torrent metadata exceeds {0} bytes")]
    TooLarge(usize),
    #[error("invalid bencode nesting")]
    InvalidNesting,
    #[error("too many bencode values")]
    TooManyItems,
    #[error("invalid bencode marker")]
    InvalidMarker,
    #[error("truncated bencode value")]
    Truncated,
    #[error("invalid bencode integer")]
    InvalidInteger,
    #[error("invalid bencode string length")]
    InvalidStringLength,
    #[error("invalid bencode dictionary key")]
    InvalidDictKey,
    #[error("{0}")]
    InvalidTorrent(&'static str),
    #[error("unsafe torrent path: {0}")]
    UnsafePath(String),
    #[error("invalid UTF-8 {0}")]
    InvalidUtf8(&'static str),
}

/// Decoded bencode value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BencodeValue {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BencodeValue>),
    Dict(BTreeMap<Vec<u8>, BencodeValue>),
}

impl BencodeValue {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[BencodeValue]> {
        match self {
            Self::List(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, BencodeValue>> {
        match self {
            Self::Dict(v) => Some(v),
            _ => None,
        }
    }
}

/// A single file entry extracted from a `.torrent` file's `info` dictionary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    pub index: usize,
    pub path: String,
    pub size: u64,
    pub sha1: Option<String>,
    pub crc32: Option<String>,
    pub md5: Option<String>,
}

/// Parsed torrent metadata including SHA-1 infohash and validated file list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetadata {
    pub name: String,
    pub infohash: String,
    pub files: Vec<TorrentFile>,
    pub by_path_cf: HashMap<String, Vec<usize>>,
}

impl TorrentMetadata {
    /// Look up files matching `path` case-insensitively.
    pub fn files_for_path(&self, path: &str) -> Vec<&TorrentFile> {
        let key = path.to_lowercase();
        self.by_path_cf
            .get(&key)
            .map(|indices| indices.iter().map(|&idx| &self.files[idx]).collect())
            .unwrap_or_default()
    }
}

struct BencodeReader<'a> {
    data: &'a [u8],
    pos: usize,
    items: usize,
    info_range: Option<Range<usize>>,
}

impl<'a> BencodeReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            items: 0,
            info_range: None,
        }
    }

    fn read(&mut self, depth: usize) -> Result<BencodeValue, BencodeError> {
        if depth > MAX_BENCODE_DEPTH || self.pos >= self.data.len() {
            return Err(BencodeError::InvalidNesting);
        }
        self.items += 1;
        if self.items > MAX_BENCODE_ITEMS {
            return Err(BencodeError::TooManyItems);
        }

        match self.data[self.pos] {
            b'i' => self.read_integer().map(BencodeValue::Int),
            b'l' => {
                self.pos += 1;
                let mut list = Vec::new();
                while self.peek()? != b'e' {
                    list.push(self.read(depth + 1)?);
                }
                self.pos += 1;
                Ok(BencodeValue::List(list))
            }
            b'd' => {
                self.pos += 1;
                let mut dict = BTreeMap::new();
                while self.peek()? != b'e' {
                    let key = match self.read(depth + 1)? {
                        BencodeValue::Bytes(b) => b,
                        _ => return Err(BencodeError::InvalidDictKey),
                    };
                    if dict.contains_key(&key) {
                        return Err(BencodeError::InvalidDictKey);
                    }
                    let value_start = self.pos;
                    let value = self.read(depth + 1)?;
                    if depth == 0 && key.as_slice() == b"info" {
                        self.info_range = Some(value_start..self.pos);
                    }
                    dict.insert(key, value);
                }
                self.pos += 1;
                Ok(BencodeValue::Dict(dict))
            }
            b'0'..=b'9' => self.read_bytes().map(BencodeValue::Bytes),
            _ => Err(BencodeError::InvalidMarker),
        }
    }

    fn peek(&self) -> Result<u8, BencodeError> {
        self.data
            .get(self.pos)
            .copied()
            .ok_or(BencodeError::Truncated)
    }

    fn read_integer(&mut self) -> Result<i64, BencodeError> {
        let start = self.pos + 1;
        let rel_end = self.data[start..]
            .iter()
            .position(|&b| b == b'e')
            .ok_or(BencodeError::Truncated)?;
        let end = start + rel_end;
        let raw = &self.data[start..end];
        if raw.is_empty()
            || raw == b"-0"
            || (raw.starts_with(b"0") && raw.len() > 1)
            || (raw.starts_with(b"-0") && raw.len() > 2)
        {
            return Err(BencodeError::InvalidInteger);
        }
        let text = std::str::from_utf8(raw).map_err(|_| BencodeError::InvalidInteger)?;
        let value = text
            .parse::<i64>()
            .map_err(|_| BencodeError::InvalidInteger)?;
        self.pos = end + 1;
        Ok(value)
    }

    fn read_bytes(&mut self) -> Result<Vec<u8>, BencodeError> {
        let rel_colon = self.data[self.pos..]
            .iter()
            .position(|&b| b == b':')
            .ok_or(BencodeError::Truncated)?;
        let colon = self.pos + rel_colon;
        let raw_len = &self.data[self.pos..colon];
        if raw_len.is_empty() || (raw_len.starts_with(b"0") && raw_len.len() > 1) {
            return Err(BencodeError::InvalidStringLength);
        }
        let len_text =
            std::str::from_utf8(raw_len).map_err(|_| BencodeError::InvalidStringLength)?;
        let len = len_text
            .parse::<usize>()
            .map_err(|_| BencodeError::InvalidStringLength)?;
        let start = colon + 1;
        let end = start.checked_add(len).ok_or(BencodeError::Truncated)?;
        if end > self.data.len() {
            return Err(BencodeError::Truncated);
        }
        self.pos = end;
        Ok(self.data[start..end].to_vec())
    }
}

/// Decode a single complete bencode value from `data`, rejecting trailing bytes.
pub fn decode(data: &[u8]) -> Result<BencodeValue, BencodeError> {
    let (value, _) = decode_with_info_range(data)?;
    Ok(value)
}

/// Decode a complete bencode value and return the raw byte range of the top-level
/// `info` dictionary value (if present) for exact SHA-1 infohash computation.
pub fn decode_with_info_range(
    data: &[u8],
) -> Result<(BencodeValue, Option<Range<usize>>), BencodeError> {
    let mut reader = BencodeReader::new(data);
    let value = reader.read(0)?;
    if reader.pos != data.len() {
        return Err(BencodeError::InvalidTorrent(
            "trailing bytes after bencode root",
        ));
    }
    Ok((value, reader.info_range))
}

/// Validate and normalize a torrent-internal relative path.
pub fn safe_torrent_path(raw: &str) -> Result<String, BencodeError> {
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('\\') || raw.contains('\\') {
        return Err(BencodeError::UnsafePath(raw.to_string()));
    }
    let mut trimmed = raw;
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.is_empty() || parts.len() > MAX_PATH_DEPTH {
        return Err(BencodeError::UnsafePath(raw.to_string()));
    }
    if is_drive_prefix(parts[0]) {
        return Err(BencodeError::UnsafePath(raw.to_string()));
    }
    for part in &parts {
        if part.is_empty() || *part == "." || *part == ".." {
            return Err(BencodeError::UnsafePath(raw.to_string()));
        }
        if part.contains(':') || part.ends_with('.') || part.ends_with(' ') {
            return Err(BencodeError::UnsafePath(raw.to_string()));
        }
        let stem = part.split('.').next().unwrap_or("").to_ascii_lowercase();
        if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
            return Err(BencodeError::UnsafePath(raw.to_string()));
        }
        if part.chars().any(|ch| (ch as u32) < 32) {
            return Err(BencodeError::UnsafePath(raw.to_string()));
        }
    }
    let normalized = parts.join("/");
    if normalized.len() > MAX_PATH_BYTES {
        return Err(BencodeError::UnsafePath("torrent path is too long".into()));
    }
    Ok(normalized)
}

fn is_drive_prefix(part: &str) -> bool {
    let bytes = part.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn decode_utf8(value: Option<&BencodeValue>, label: &'static str) -> Result<String, BencodeError> {
    let bytes = value
        .and_then(BencodeValue::as_bytes)
        .ok_or(BencodeError::InvalidTorrent(label))?;
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|_| BencodeError::InvalidUtf8(label))
}

fn decode_hash(value: Option<&BencodeValue>, byte_length: usize) -> Option<String> {
    let bytes = value?.as_bytes()?;
    if bytes.len() == byte_length {
        return Some(hex::encode(bytes));
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.len() == byte_length * 2 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(text.to_ascii_lowercase());
    }
    None
}

/// Parse `.torrent` bytes into validated `TorrentMetadata` with SHA-1 infohash.
pub fn parse_torrent_metadata(data: &[u8]) -> Result<TorrentMetadata, BencodeError> {
    if data.len() > MAX_TORRENT_BYTES {
        return Err(BencodeError::TooLarge(MAX_TORRENT_BYTES));
    }

    let (root, info_range) = decode_with_info_range(data)?;
    let root_dict = root
        .as_dict()
        .ok_or(BencodeError::InvalidTorrent("invalid torrent root"))?;
    let info_val = root_dict
        .get(b"info".as_slice())
        .ok_or(BencodeError::InvalidTorrent(
            "torrent has no info dictionary",
        ))?;
    let info = info_val.as_dict().ok_or(BencodeError::InvalidTorrent(
        "torrent has no info dictionary",
    ))?;
    let info_range = info_range.ok_or(BencodeError::InvalidTorrent(
        "torrent has no info dictionary",
    ))?;

    let mut hasher = Sha1::new();
    hasher.update(&data[info_range]);
    let infohash = hex::encode(hasher.finalize());

    let name = safe_torrent_path(&decode_utf8(info.get(b"name".as_slice()), "torrent name")?)?;

    let mut files = Vec::new();
    let mut total_size: u64 = 0;

    if let Some(raw_files_val) = info.get(b"files".as_slice()) {
        let raw_files = raw_files_val
            .as_list()
            .ok_or(BencodeError::InvalidTorrent("torrent has no files"))?;
        if raw_files.is_empty() {
            return Err(BencodeError::InvalidTorrent("torrent has no files"));
        }
        if raw_files.len() > MAX_TORRENT_FILES {
            return Err(BencodeError::InvalidTorrent("torrent has too many files"));
        }
        for (index, raw_file) in raw_files.iter().enumerate() {
            let file_dict = raw_file
                .as_dict()
                .ok_or(BencodeError::InvalidTorrent("invalid torrent file"))?;
            let size_i64 = file_dict
                .get(b"length".as_slice())
                .and_then(BencodeValue::as_int)
                .ok_or(BencodeError::InvalidTorrent("invalid torrent file"))?;
            if size_i64 < 0 {
                return Err(BencodeError::InvalidTorrent("invalid torrent file"));
            }
            let size = size_i64 as u64;
            let raw_path = file_dict
                .get(b"path".as_slice())
                .and_then(BencodeValue::as_list)
                .ok_or(BencodeError::InvalidTorrent("invalid torrent file"))?;
            let mut segments = Vec::with_capacity(raw_path.len());
            for seg in raw_path {
                segments.push(decode_utf8(Some(seg), "torrent path")?);
            }
            let path = safe_torrent_path(&segments.join("/"))?;
            total_size = total_size
                .checked_add(size)
                .ok_or(BencodeError::InvalidTorrent(
                    "torrent collection is too large",
                ))?;
            if total_size > MAX_COLLECTION_BYTES {
                return Err(BencodeError::InvalidTorrent(
                    "torrent collection is too large",
                ));
            }
            files.push(TorrentFile {
                index,
                path,
                size,
                sha1: decode_hash(file_dict.get(b"sha1".as_slice()), 20),
                crc32: decode_hash(file_dict.get(b"crc32".as_slice()), 4),
                md5: decode_hash(file_dict.get(b"md5sum".as_slice()), 16),
            });
        }
    } else {
        let size_i64 = info
            .get(b"length".as_slice())
            .and_then(BencodeValue::as_int)
            .ok_or(BencodeError::InvalidTorrent("invalid torrent file"))?;
        if size_i64 < 0 {
            return Err(BencodeError::InvalidTorrent("invalid torrent file"));
        }
        let size = size_i64 as u64;
        if size > MAX_COLLECTION_BYTES {
            return Err(BencodeError::InvalidTorrent(
                "torrent collection is too large",
            ));
        }
        files.push(TorrentFile {
            index: 0,
            path: name.clone(),
            size,
            sha1: decode_hash(info.get(b"sha1".as_slice()), 20),
            crc32: decode_hash(info.get(b"crc32".as_slice()), 4),
            md5: decode_hash(info.get(b"md5sum".as_slice()), 16),
        });
    }

    let mut by_path_cf: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, item) in files.iter().enumerate() {
        by_path_cf
            .entry(item.path.to_lowercase())
            .or_default()
            .push(idx);
    }

    Ok(TorrentMetadata {
        name,
        infohash,
        files,
        by_path_cf,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bencode_bytes(b: &[u8]) -> Vec<u8> {
        let mut out = format!("{}:", b.len()).into_bytes();
        out.extend_from_slice(b);
        out
    }

    #[test]
    fn decode_primitives_and_reject_malformed() {
        assert_eq!(decode(b"i42e").unwrap(), BencodeValue::Int(42));
        assert_eq!(decode(b"i0e").unwrap(), BencodeValue::Int(0));
        assert_eq!(decode(b"i-7e").unwrap(), BencodeValue::Int(-7));
        assert_eq!(
            decode(b"4:spam").unwrap(),
            BencodeValue::Bytes(b"spam".to_vec())
        );
        assert_eq!(
            decode(b"li1e3:twoe").unwrap(),
            BencodeValue::List(vec![
                BencodeValue::Int(1),
                BencodeValue::Bytes(b"two".to_vec())
            ])
        );

        assert_eq!(decode(b"i-0e"), Err(BencodeError::InvalidInteger));
        assert_eq!(decode(b"i01e"), Err(BencodeError::InvalidInteger));
        assert_eq!(decode(b"01:a"), Err(BencodeError::InvalidStringLength));
        assert_eq!(decode(b"d1:ai1e1:ai2ee"), Err(BencodeError::InvalidDictKey));
        assert!(decode(b"i1ei2e").is_err());
    }

    #[test]
    fn parse_single_and_multifile_torrent_and_infohash() {
        let mut info = Vec::new();
        info.extend_from_slice(b"d5:filesld6:lengthi1024e4:pathl4:roms8:game.zipe4:sha120:");
        info.extend_from_slice(&[0xab; 20]);
        info.extend_from_slice(b"5:crc328:deadbeefee4:name10:collectione");

        let mut expected_hasher = Sha1::new();
        expected_hasher.update(&info);
        let expected_infohash = hex::encode(expected_hasher.finalize());

        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d8:announce");
        torrent.extend_from_slice(&bencode_bytes(b"https://tracker.example/announce"));
        torrent.extend_from_slice(b"4:info");
        torrent.extend_from_slice(&info);
        torrent.push(b'e');

        let meta = parse_torrent_metadata(&torrent).unwrap();
        assert_eq!(meta.name, "collection");
        assert_eq!(meta.infohash, expected_infohash);
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.files[0].path, "roms/game.zip");
        assert_eq!(meta.files[0].size, 1024);
        assert_eq!(meta.files[0].sha1.as_deref(), Some(&"ab".repeat(20)[..]));
        assert_eq!(meta.files[0].crc32.as_deref(), Some("deadbeef"));
        assert_eq!(meta.files_for_path("ROMS/GAME.ZIP").len(), 1);
    }

    #[test]
    fn reject_unsafe_torrent_paths() {
        assert!(safe_torrent_path("roms/game.zip").is_ok());
        assert_eq!(
            safe_torrent_path("./roms/game.zip").unwrap(),
            "roms/game.zip"
        );
        assert!(safe_torrent_path("/etc/passwd").is_err());
        assert!(safe_torrent_path("roms/../secret").is_err());
        assert!(safe_torrent_path("roms\\game.zip").is_err());
        assert!(safe_torrent_path("C:game.zip").is_err());
        assert!(safe_torrent_path("roms/CON.txt").is_err());
        assert!(safe_torrent_path("roms/bad.").is_err());
        assert!(safe_torrent_path("roms/bad\x01name").is_err());
    }
}
