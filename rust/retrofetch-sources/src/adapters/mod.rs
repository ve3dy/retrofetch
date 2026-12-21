//! Source adapter implementations and primary type re-exports.

pub mod archive_org;
pub mod bios;
pub mod coolrom;
pub mod minerva_http;
pub mod minerva_torrent;
pub mod romsfun;
pub mod romsim;
pub mod romslab;
pub mod romsretro;
pub mod switch_archive;
pub mod telegram_switch;
pub mod vimm;

pub use archive_org::ArchiveOrgSource;
pub use bios::BiosSource;
pub use coolrom::CoolRomSource;
pub use minerva_http::MinervaHttpSource;
pub use minerva_torrent::MinervaTorrentSource;
pub use romsfun::RomsfunSource;
pub use romsim::RomsimSource;
pub use romslab::RomsLabSource;
pub use romsretro::RomsretroSource;
pub use switch_archive::{SwitchArchiveBase, SwitchArchiveConfig};
pub use telegram_switch::{SharedTelegramFeed, TelegramSwitchSource};
pub use vimm::VimmSource;
