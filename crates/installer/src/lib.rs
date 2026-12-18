//! PopCap installer handling, shared by the native CLI and the browser build.
//!
//! An installer is a PE stub whose overlay starts with "u32 overlay_offset,
//! u32 version (=2)" followed by a Microsoft Cabinet.  Two-stage (DRM
//! wrapped) games ship a launcher "<GameExe>" and an encrypted
//! "<GameExe stem>.dat" in "files/<GameDir>/"; [stage2] turns the .dat back
//! into the real game executable.

pub mod cabinet;
pub mod installer;
pub mod pe;
pub mod stage2;

pub use installer::{ExtractedGame, ExtractedFile, GameLayout, Installer, InstallerKind};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a PopCap installer: {0}")]
    Format(String),
    #[error("no encrypted second stage (single-stage installer)")]
    NotTwoStage,
    #[error("second-stage container: {0}")]
    Stage2(String),
    #[error("cabinet: {0}")]
    Cab(String),
}

pub type Result<T> = std::result::Result<T, Error>;
