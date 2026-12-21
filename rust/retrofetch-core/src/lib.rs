//! Core Retrofetch domain logic: config, catalog, state, wantlist caching, and events.

pub mod catalog;
pub mod config;
pub mod coverage;
pub mod dat;
pub mod dat_fetch;
pub mod events;
pub mod extractor;
pub mod fs_util;
pub mod library_audit;
pub mod organizer;
pub mod ranker;
pub mod report;
pub mod resources;
pub mod sanitize;
pub mod state;
pub mod wantlist_cache;
