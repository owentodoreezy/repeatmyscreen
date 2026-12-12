//! Всё, что зависит от Windows: объявление служб, Media Foundation, wgpu, WASAPI.
//! На других ОС крейт собирается пустым, чтобы `cargo test` по протоколу
//! работал на любой машине.

#[cfg(windows)]
pub mod dnssd;

#[cfg(windows)]
pub mod console;

#[cfg(windows)]
pub mod decoder;

#[cfg(windows)]
pub mod instance;

/// Раскладка NV12 – без Windows, чтобы тестировать везде.
pub mod nv12;

#[cfg(windows)]
pub mod autostart;
