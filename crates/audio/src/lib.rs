//! Звук повтора экрана: декодер AAC-ELD и проигрыватель с синхронизацией по картинке.

pub mod eld;
pub mod player;
pub mod resample;

pub use eld::{AudioConfig, EldDecoder, EldError};
pub use player::{Player, PlayerStats, Timing};
