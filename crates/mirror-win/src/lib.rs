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

/// Язык интерфейса пользователя, независимо от региональных форматов.
#[cfg(windows)]
pub fn ui_language() -> viewer::i18n::Lang {
    // Функция не принимает указателей и не требует инициализации.
    viewer::i18n::Lang::from_windows(unsafe {
        windows::Win32::Globalization::GetUserDefaultUILanguage()
    })
}
