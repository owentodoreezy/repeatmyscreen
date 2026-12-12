//! Настройки программы: `config.toml` в папке данных (на Windows –
//! `%APPDATA%\RepeatMyScreen`). Пишутся сразу, как только что-то поменяли в окне.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Имя ПК в «Повторе экрана».
    pub name: String,
    /// Окно поверх всех окон.
    pub on_top: bool,
    /// Повтор сразу на весь экран.
    pub fullscreen: bool,
    /// ✕ прячет окно в трей, а не закрывает программу.
    pub close_to_tray: bool,
    /// Спрашивать код у нового телефона.
    pub pin: bool,
    /// Поправка звука относительно картинки, мс: плюс – звук позже.
    pub audio_offset_ms: i64,
}

impl Default for Config {
    fn default() -> Self {
        let s = viewer::home::Settings::default();
        Self {
            name: s.name,
            on_top: s.on_top,
            fullscreen: s.fullscreen,
            close_to_tray: s.close_to_tray,
            pin: s.pin,
            audio_offset_ms: s.audio_offset_ms,
        }
    }
}

pub fn path(dir: &Path) -> PathBuf {
    dir.join("config.toml")
}

/// Читает настройки; файла нет или он испорчен – настройки по умолчанию.
pub fn load(dir: &Path) -> Config {
    let path = path(dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!(
                "настройки в {} не прочитаны, беру по умолчанию: {e}",
                path.display()
            );
            Config::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => {
            tracing::warn!("настройки в {} не прочитаны: {e}", path.display());
            Config::default()
        }
    }
}

/// Записывает настройки: сначала во временный файл, потом подменяет –
/// так сбой посреди записи не портит старый файл.
pub fn save(dir: &Path, config: &Config) -> Result<(), String> {
    let path = path(dir);
    let text = toml::to_string_pretty(config).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_defaults() {
        let dir =
            std::env::temp_dir().join(format!("repeatmyscreen-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(load(&dir), Config::default());
        let c = Config {
            name: "Кухня".into(),
            on_top: true,
            fullscreen: false,
            close_to_tray: true,
            pin: true,
            audio_offset_ms: -40,
        };
        save(&dir, &c).unwrap();
        assert_eq!(load(&dir), c);
        // Недостающие поля – по умолчанию, лишние не мешают.
        std::fs::write(path(&dir), "name = \"Зал\"\nlater = 1\n").unwrap();
        let c = load(&dir);
        assert_eq!(c.name, "Зал");
        assert!(!c.on_top);
        // Испорченный файл – настройки по умолчанию.
        std::fs::write(path(&dir), "name = ").unwrap();
        assert_eq!(load(&dir), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
