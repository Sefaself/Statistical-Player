//! Library management: folder scanner, metadata tagger, SQLite database, cover cache, and audit tool.

pub mod album_rules;
pub mod art;
pub mod audit;
pub mod db;
pub mod loader;
pub mod query;
pub mod scanner;
pub mod stats;
pub mod store;
pub mod waveform_store;

pub use audit::{AuditReport, FileAuditResult, FileAuditStatus, audit_single_file, run_audit};
pub use loader::{LoaderEvent, load_folder, natural_cmp, sort_tracks};
