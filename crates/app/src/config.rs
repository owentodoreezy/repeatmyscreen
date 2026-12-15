//! Настройки программы: `config.toml` в папке данных (на Windows –
//! `%APPDATA%\RepeatMyScreen`). Пишутся сразу, как только что-то поменяли в окне.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use viewer::i18n::Language;

// Сериализация остаётся в приложении, чтобы viewer не зависел от serde.
mod language {
    use serde::{Deserialize, Deserializer, Serializer};
    use viewer::i18n::Language;

    pub fn serialize<S: Serializer>(lang: &Language, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(match lang {
            Language::Auto => "auto",
            Language::Ru => "ru",
            Language::En => "en",
        })
    }

    // Незнакомое значение не должно сбрасывать остальные настройки.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Language, D::Error> {
        let text = String::deserialize(d)?;
        Ok(match text.trim().to_ascii_lowercase().as_str() {
            "ru" => Language::Ru,
            "en" => Language::En,
            "auto" => Language::Auto,
            _ => {
                tracing::warn!("неизвестный язык «{text}» в настройках, беру «auto»");
                Language::Auto
            }
        })
    }
}

#[cfg(windows)]
pub use mirror_win::ui_language as system_language;

#[cfg(not(windows))]
pub fn system_language() -> viewer::i18n::Lang {
    viewer::i18n::Lang::from_env()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(with = "language")]
    pub language: Language,
    /// Имя ПК в «Повторе экрана».
    #[serde(default)]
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
            language: Language::Auto,
            name: system_language().texts().pc.into(),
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

/// Настройки для папки без `config.toml`. Версии до 1.1.0 не записывали файл,
/// пока в окне ничего не меняли, и всегда называли ПК «Мой ПК». Если ключи
/// устройства уже есть, это обновление: имя остаётся прежним, чтобы ПК не
/// сменил название в «Повторе экрана».
fn missing(dir: &Path) -> Config {
    let mut cfg = Config::default();
    if dir.join(discovery::identity::IDENTITY_FILE).exists() {
        cfg.name = viewer::i18n::RU.pc.into();
    }
    cfg
}

/// Читает настройки; файла нет или он испорчен – настройки по умолчанию.
pub fn load(dir: &Path) -> Config {
    let path = path(dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str::<Config>(&text) {
            Ok(mut cfg) => {
                if cfg.name.is_empty() {
                    cfg.name = cfg.language.resolve(system_language()).texts().pc.into();
                }
                cfg
            }
            Err(e) => {
                tracing::warn!(
                    "настройки в {} не прочитаны, беру по умолчанию: {e}",
                    path.display()
                );
                Config::default()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing(dir),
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
            language: Language::En,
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
        assert_eq!(c.language, Language::Auto);
        for (key, language) in [
            ("auto", Language::Auto),
            ("ru", Language::Ru),
            ("en", Language::En),
        ] {
            let mut updated = c.clone();
            updated.language = language;
            save(&dir, &updated).unwrap();
            let text = std::fs::read_to_string(path(&dir)).unwrap();
            assert!(text.contains(&format!("language = \"{key}\"")));
            assert_eq!(load(&dir), updated);
        }
        assert!(!c.on_top);
        for (lang, name) in [("ru", "Мой ПК"), ("en", "My PC")] {
            std::fs::write(path(&dir), format!("language = \"{lang}\"")).unwrap();
            assert_eq!(load(&dir).name, name);
        }
        // Незнакомый язык не сбрасывает остальные настройки.
        std::fs::write(
            path(&dir),
            "language = \"de\"\nname = \"Зал\"\npin = true\n",
        )
        .unwrap();
        let c = load(&dir);
        assert_eq!(c.language, Language::Auto);
        assert_eq!(c.name, "Зал");
        assert!(c.pin);
        // Испорченный файл – настройки по умолчанию.
        std::fs::write(path(&dir), "name = ").unwrap();
        assert_eq!(load(&dir), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_without_config_keeps_old_name() {
        let dir = std::env::temp_dir().join(format!(
            "repeatmyscreen-config-upgrade-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Новая установка: имя по языку системы.
        assert_eq!(load(&dir), Config::default());
        // Ключи устройства от прежней версии, файла настроек нет.
        std::fs::write(dir.join(discovery::identity::IDENTITY_FILE), b"").unwrap();
        let c = load(&dir);
        assert_eq!(c.name, "Мой ПК");
        assert_eq!(c.language, Language::Auto);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
