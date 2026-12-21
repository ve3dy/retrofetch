//! Retrofetch HTTP/torrent source adapters, resumable downloader, orchestrator, and handheld ADB.

pub mod adapters;
pub mod bencode;
pub mod deps;
pub mod dispatcher;
pub mod downloader;
pub mod handheld;
pub mod host_resolvers;
pub mod http;
pub mod orchestrator;
pub mod qbittorrent;
pub mod registry;
pub mod torrent;
pub mod transfer;
pub mod types;
pub mod wantlist_fetcher;
